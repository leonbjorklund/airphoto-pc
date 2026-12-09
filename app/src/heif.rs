use std::fs::File;
use std::io;
use std::path::Path;
use std::ptr;

use heifer::{Options, ReadError, decode_reader_srgb_rgba8, read_metadata_reader};
use windows::Win32::Foundation::{E_POINTER, GENERIC_WRITE, STG_E_MEDIUMFULL};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, CLSID_WICJpegEncoder, GUID_WICPixelFormat24bppBGR, IWICBitmapEncoder,
    IWICImagingFactory, WICBitmapEncoderNoCache, WICConvertBitmapSource,
    WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PVCHF_DEFAULT, PropVariantChangeType,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::Variant::VT_LPSTR;
use windows::core::{Error, HSTRING, Result, w};

use crate::shell::on_sta;

// Generated orange/navy test pattern: 96 x 64, HEVC 4:2:0, a quarter turn, no thumbnail.
const HEIC_PROBE: &[u8] = include_bytes!("heic-probe.heic");

fn factory() -> Result<IWICImagingFactory> {
    unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
}

pub fn windows_can_decode() -> bool {
    on_sta(|| probe().is_ok())
}

fn probe() -> Result<()> {
    unsafe {
        let factory = factory()?;
        let stream = factory.CreateStream()?;
        stream.InitializeFromMemory(HEIC_PROBE)?;
        let decoder = factory.CreateDecoderFromStream(
            &stream,
            ptr::null(),
            WICDecodeMetadataCacheOnDemand,
        )?;
        let frame = decoder.GetFrame(0)?;
        let pixels = WICConvertBitmapSource(&GUID_WICPixelFormat24bppBGR, &frame)?;
        let (mut width, mut height) = (0, 0);
        pixels.GetSize(&mut width, &mut height)?;
        pixels.CopyPixels(ptr::null(), width * 3, &mut [0; 96 * 64 * 3])
    }
}

/// Converts to full-resolution sRGB JPEG.
pub fn convert(original: &Path, temporary: &Path) -> io::Result<()> {
    let file = File::open(original)?;
    let metadata = read_metadata_reader(&file).map_err(decode_error)?;
    let date = metadata.exif_fields().and_then(|exif| exif.date_time());
    let image = decode_reader_srgb_rgba8(&file, &Options::new().with_max_threads(1))
        .map_err(decode_error)?;
    let (width, height) = (image.width, image.height);
    let mut bgr = image.into_rgb8();
    for pixel in bgr.chunks_exact_mut(3) {
        pixel.swap(0, 2);
    }
    let path = crate::store::verbatim(temporary)?;
    on_sta(|| write_jpeg(&path, width, height, &bgr, date)).map_err(|error| {
        if error.code() == STG_E_MEDIUMFULL {
            io::Error::new(io::ErrorKind::StorageFull, error)
        } else {
            crate::store::os_error(error)
        }
    })
}

fn decode_error(error: ReadError) -> io::Error {
    match error {
        ReadError::Io(e) if e.kind() != io::ErrorKind::UnexpectedEof => e,
        error => io::Error::new(io::ErrorKind::InvalidData, error),
    }
}

fn write_jpeg(path: &Path, width: u32, height: u32, bgr: &[u8], date: Option<&str>) -> Result<()> {
    unsafe {
        let factory = factory()?;
        let stream = factory.CreateStream()?;
        stream.InitializeFromFilename(&HSTRING::from(path.as_os_str()), GENERIC_WRITE.0)?;
        let encoder: IWICBitmapEncoder =
            CoCreateInstance(&CLSID_WICJpegEncoder, None, CLSCTX_INPROC_SERVER)?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let mut frame = None;
        encoder.CreateNewFrame(&mut frame, ptr::null_mut())?;
        let frame = frame.ok_or_else(|| Error::from_hresult(E_POINTER))?;
        // The native JPEG encoder's default quality is 0.9.
        frame.Initialize(None)?;
        frame.SetSize(width, height)?;
        let mut format = GUID_WICPixelFormat24bppBGR;
        frame.SetPixelFormat(&mut format)?;
        if let Some(date) = date {
            let mut ascii = PROPVARIANT::default();
            PropVariantChangeType(
                &mut ascii,
                &PROPVARIANT::from(date),
                PVCHF_DEFAULT,
                VT_LPSTR,
            )?;
            frame
                .GetMetadataQueryWriter()?
                .SetMetadataByName(w!("/app1/ifd/exif/{ushort=36867}"), &ascii)?;
        }
        frame.WritePixels(height, width * 3, bgr)?;
        frame.Commit()?;
        encoder.Commit()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use windows::Win32::Foundation::GENERIC_READ;

    #[test]
    fn jpeg_keeps_full_rotated_image_color_and_capture_date() {
        let input = std::env::temp_dir().join(format!("{}.heic", uuid::Uuid::new_v4()));
        let output = input.with_extension("partial");
        fs::write(&input, HEIC_PROBE).unwrap();
        convert(&input, &output).unwrap();
        on_sta(|| unsafe {
            let decoder = factory()
                .unwrap()
                .CreateDecoderFromFilename(
                    &HSTRING::from(output.as_os_str()),
                    None,
                    GENERIC_READ,
                    WICDecodeMetadataCacheOnDemand,
                )
                .unwrap();
            let frame = decoder.GetFrame(0).unwrap();
            let (mut width, mut height) = (0, 0);
            frame.GetSize(&mut width, &mut height).unwrap();
            assert_eq!((width, height), (64, 96));
            let mut bgr = vec![0; (width * height * 3) as usize];
            WICConvertBitmapSource(&GUID_WICPixelFormat24bppBGR, &frame)
                .unwrap()
                .CopyPixels(ptr::null(), width * 3, &mut bgr)
                .unwrap();
            let first = &bgr[..3];
            let last = &bgr[bgr.len() - 3..];
            assert!(
                first[0] < 15 && first[1] > 145 && first[2] > 235,
                "{first:?}"
            );
            assert!(last[0] > 110 && last[1] < 15 && last[2] < 15, "{last:?}");
            let mut date = PROPVARIANT::default();
            frame
                .GetMetadataQueryReader()
                .unwrap()
                .GetMetadataByName(w!("/app1/ifd/exif/{ushort=36867}"), &mut date)
                .unwrap();
            assert_eq!(date.to_string(), "2026:01:02 03:04:05");
        });
        assert_eq!(fs::read(&input).unwrap(), HEIC_PROBE);
        fs::remove_file(input).unwrap();
        fs::remove_file(output).unwrap();
    }

    #[test]
    fn damaged_heic_does_not_produce_a_jpeg() {
        let input = std::env::temp_dir().join(format!("{}.heic", uuid::Uuid::new_v4()));
        let output = input.with_extension("partial");
        fs::write(&input, &HEIC_PROBE[..HEIC_PROBE.len() / 2]).unwrap();
        assert_eq!(
            convert(&input, &output).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(!output.exists());
        fs::remove_file(input).unwrap();
    }
}
