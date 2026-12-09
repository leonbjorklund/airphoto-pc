using System;
using System.ComponentModel;
using System.Diagnostics;
using System.Drawing;
using System.IO;
using System.Net;
using System.Security.Cryptography;
using System.Windows.Forms;
using Microsoft.Win32;

internal static class SetupHelper
{
    private const string AppleUrl = "https://swcdn.apple.com/content/downloads/20/49/047-76422/qcw2a7028lr8yp4rdkrfyzkvlhi9q1gg2g/AppleMobileDeviceSupport64.msi";
    private const string AppleSha256 = "B60533FB54E7BD81FFC52D99678A9CCE04E58CB54A76281BD7B1309F20D360E9";
    private const string AppleUpgradeCode = "{5CF0656E-F3B8-11DB-BA81-804E56D89593}";
    private static readonly Version AppleMinimumVersion = new Version("19.4.0.10");
    private const string WebView2Url = "https://go.microsoft.com/fwlink/p/?LinkId=2124703";

    [STAThread]
    private static int Main(string[] args)
    {
        try
        {
            if (args.Length != 1) throw new ArgumentException("Expected check-apple, license-apple, install-apple or install-webview2.");
            string action = args[0];
            if (action == "install-webview2") return InstallWebView2();
            dynamic installer = Activator.CreateInstance(Type.GetTypeFromProgID("WindowsInstaller.Installer", true));
            if (action == "check-apple") return AppleInstalled(installer) ? 0 : 1;
            if (action != "license-apple" && action != "install-apple") throw new ArgumentException("Unknown setup action.");
            string path = Path.Combine(AppDomain.CurrentDomain.BaseDirectory, "AppleMobileDeviceSupport64.msi");
            if (!File.Exists(path)) Download(AppleUrl, path);
            // Prevent replacement between validation and Windows Installer reading the package.
            using (FileStream file = File.OpenRead(path))
            {
                using (SHA256 sha = SHA256.Create())
                {
                    if (BitConverter.ToString(sha.ComputeHash(file)).Replace("-", "") != AppleSha256)
                        throw new InvalidDataException("The Apple download checksum did not match.");
                }
                Verify(file, "Apple Inc.");
                if (action == "license-apple")
                {
                    ShowLicense(installer, path);
                    return 0;
                }
                return Run(new ProcessStartInfo(Path.Combine(Environment.SystemDirectory, "msiexec.exe"),
                    "/i \"" + path + "\" /quiet /norestart") { UseShellExecute = true, Verb = "runas" });
            }
        }
        catch (Exception ex)
        {
            Console.Error.WriteLine(ex.Message);
            var win32 = ex as Win32Exception;
            return win32 != null && win32.NativeErrorCode == 1223 ? 1223 : 1603;
        }
    }

    private static bool AppleInstalled(dynamic installer)
    {
        if (Registry.GetValue(@"HKEY_LOCAL_MACHINE\SYSTEM\CurrentControlSet\Services\Apple Mobile Device Service",
            "ImagePath", null) == null) return false;
        foreach (string product in installer.RelatedProducts[AppleUpgradeCode])
        {
            if ((int)installer.ProductState[product] != 5) continue;
            Version version;
            if (Version.TryParse((string)installer.ProductInfo[product, "VersionString"], out version) &&
                version >= AppleMinimumVersion) return true;
        }
        return false;
    }

    private static int InstallWebView2()
    {
        string path = Path.Combine(AppDomain.CurrentDomain.BaseDirectory, "MicrosoftEdgeWebview2Setup.exe");
        Download(WebView2Url, path);
        using (FileStream file = File.OpenRead(path))
        {
            Verify(file, "Microsoft Corporation");
            return Run(new ProcessStartInfo(path, "/silent /install") { UseShellExecute = false });
        }
    }

    private static void Download(string url, string path)
    {
        ServicePointManager.SecurityProtocol = SecurityProtocolType.Tls12;
        HttpWebRequest request = (HttpWebRequest)WebRequest.Create(url);
        request.Timeout = request.ReadWriteTimeout = 180000;
        using (WebResponse response = request.GetResponse())
        using (FileStream output = File.Create(path))
        {
            response.GetResponseStream().CopyTo(output);
        }
    }

    private static void Verify(FileStream file, string signer)
    {
        string name = Path.GetFileName(file.Name);
        string shell = Path.Combine(Environment.SystemDirectory, @"WindowsPowerShell\v1.0\powershell.exe");
        string command = "$ErrorActionPreference='Stop'; $s=Get-AuthenticodeSignature -LiteralPath '" + name +
            "'; if($s.Status -ne 'Valid' -or $s.SignerCertificate.GetNameInfo('SimpleName',$false) -ne '" + signer + "') { exit 1 }";
        ProcessStartInfo start = new ProcessStartInfo(shell, "-NoLogo -NoProfile -NonInteractive -Command \"" + command + "\"");
        start.WorkingDirectory = Path.GetDirectoryName(file.Name);
        start.UseShellExecute = false;
        start.CreateNoWindow = true;
        start.EnvironmentVariables["PSModulePath"] = Path.Combine(Path.GetDirectoryName(shell), "Modules");
        if (Run(start) != 0) throw new InvalidDataException("Windows could not verify that " + signer + " signed " + name + ".");
    }

    private static int Run(ProcessStartInfo start)
    {
        using (Process process = Process.Start(start))
        {
            process.WaitForExit();
            return process.ExitCode;
        }
    }

    private static void ShowLicense(dynamic installer, string path)
    {
        dynamic database = installer.OpenDatabase(path, 0);
        dynamic view = database.OpenView("SELECT `Text` FROM `Control` WHERE `Dialog_`='SLA' AND `Control`='Memo'");
        view.Execute();
        string rtf = view.Fetch().StringData[1];
        view.Close();
        Application.EnableVisualStyles();
        using (Form form = new Form())
        using (RichTextBox text = new RichTextBox())
        {
            form.Text = "Apple Software License Agreement";
            form.Size = new Size(700, 515);
            form.MinimizeBox = false;
            form.StartPosition = FormStartPosition.CenterScreen;
            text.Dock = DockStyle.Fill;
            text.ReadOnly = true;
            text.Rtf = rtf;
            form.Controls.Add(text);
            form.ShowDialog();
        }
    }
}
