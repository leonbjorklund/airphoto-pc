Unicode true
!include "MUI2.nsh"
!include "x64.nsh"
!include "FileFunc.nsh"

!define PRODUCT "AirPhoto PC"
!define APP "AirPhotoPC.exe"
!define MUI_ICON "..\app\icons\icon.ico"
!define MUI_UNICON "${MUI_ICON}"
!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\AirPhotoPC"
!define RUN_KEY "Software\Microsoft\Windows\CurrentVersion\Run"
!define AUMID_KEY "Software\Classes\AppUserModelId\${ID}"
!define WEBVIEW2_KEY "Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}"

Name "${PRODUCT}"
OutFile "${OUTPUT}"
InstallDir "$LOCALAPPDATA\Programs\${PRODUCT}"
RequestExecutionLevel user
AutoCloseWindow true
ManifestDPIAware true
SetCompressor /SOLID lzma
VIProductVersion "${VERSION}.0"
VIAddVersionKey /LANG=1033 "ProductName" "${PRODUCT}"
VIAddVersionKey /LANG=1033 "FileDescription" "${PRODUCT} Setup"
VIAddVersionKey /LANG=1033 "FileVersion" "${VERSION}"
VIAddVersionKey /LANG=1033 "ProductVersion" "${VERSION}"
VIAddVersionKey /LANG=1033 "LegalCopyright" ""
!ifdef SIGN
  !uninstfinalize '${SIGN} "%1"' = 0
  !uninstfinalize 'signtool.exe verify /pa "%1"' = 0
!endif

Var AppleNeeded
Var RestartPending
Var WasRunning

!define MUI_CUSTOMFUNCTION_ABORT UserAbort
Page custom ApplePage
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

!macro RunSetupHelper action result
  nsExec::ExecToStack '"$PLUGINSDIR\SetupHelper.exe" ${action}'
  Pop ${result}
  Pop $1
!macroend

Function .onInit
  ${IfNot} ${IsNativeAMD64}
    MessageBox MB_OK|MB_ICONSTOP "This installer requires a 64-bit Intel or AMD PC." /SD IDOK
    SetErrorLevel 1603
    Abort
  ${EndIf}
  SetRegView 64
  InitPluginsDir
  SetOutPath "$PLUGINSDIR"
  File "/oname=SetupHelper.exe" "${HELPER}"
  !insertmacro RunSetupHelper check-apple $AppleNeeded
  ${If} ${Silent}
    ${GetParameters} $0
    ${GetOptions} $0 "/INTERACTIVE" $2
    ${IfNot} ${Errors}
      SetSilent normal
    ${EndIf}
  ${EndIf}
  ${If} $AppleNeeded == 1
    ${If} ${Silent}
      ${GetOptions} $0 "/ACCEPTAPPLE=" $1
      ${If} ${Errors}
      ${OrIf} $1 != "YES"
        SetErrorLevel 1602
        Abort
      ${EndIf}
    ${EndIf}
  ${ElseIf} $AppleNeeded != 0
    MessageBox MB_OK|MB_ICONSTOP "Windows could not check for Apple Mobile Device Support.$\r$\n$1" /SD IDOK
    SetErrorLevel 1603
    Abort
  ${EndIf}
FunctionEnd

Function UserAbort
  SetErrorLevel 1602
FunctionEnd

Function ApplePage
  ${If} $AppleNeeded != 1
    Abort
  ${EndIf}
  !insertmacro MUI_HEADER_TEXT "Pair with your iPhone" "Windows needs Apple Mobile Device Support."
  nsDialogs::Create 1018
  Pop $0
  ${NSD_CreateLabel} 0 0 100% 28u "Setup will download and install Apple Mobile Device Support so this PC can pair with your iPhone. Windows will ask an administrator to approve it."
  Pop $0
  ${NSD_CreateLink} 0 34u 100% 14u "Read Apple's software license"
  Pop $0
  ${NSD_OnClick} $0 OpenAppleLicense
  ${NSD_CreateCheckbox} 0 58u 100% 24u "I accept Apple's license and agree to install Apple Mobile Device Support."
  Pop $0
  ${NSD_OnClick} $0 AppleAcceptChanged
  GetDlgItem $0 $HWNDPARENT 1
  EnableWindow $0 0
  nsDialogs::Show
FunctionEnd

Function AppleAcceptChanged
  Pop $0
  ${NSD_GetState} $0 $0
  GetDlgItem $1 $HWNDPARENT 1
  EnableWindow $1 $0
FunctionEnd

Function OpenAppleLicense
  Pop $0
  !insertmacro RunSetupHelper license-apple $0
  ${If} $0 != 0
    MessageBox MB_OK|MB_ICONSTOP "Setup could not open Apple's license.$\r$\n$1"
  ${EndIf}
FunctionEnd

Function .onInstSuccess
  ${If} $RestartPending == 1
    MessageBox MB_OK|MB_ICONINFORMATION "Restart Windows to finish installing Apple Mobile Device Support." /SD IDOK
    SetErrorLevel 3010
  ${ElseIfNot} ${Silent}
    ClearErrors
    Exec '"$INSTDIR\${APP}"'
    ${If} ${Errors}
      MessageBox MB_OK|MB_ICONEXCLAMATION "Setup could not open ${PRODUCT}. Open it from the Start menu."
    ${EndIf}
  ${ElseIf} $WasRunning <> 0
    ; A normal uninstall cannot close an app relaunched with admin rights.
    System::Call 'shell32::IsUserAnAdmin() i .r0'
    ${If} $0 = 0
      Exec '"$INSTDIR\${APP}" --background --after-update'
    ${EndIf}
  ${EndIf}
FunctionEnd

Section
  ${If} $AppleNeeded == 1
    DetailPrint "Downloading and installing Apple Mobile Device Support..."
    !insertmacro RunSetupHelper install-apple $0
    ${If} $0 == 3010
    ${OrIf} $0 == 1641
      StrCpy $RestartPending 1
    ${ElseIf} $0 == 1223
    ${OrIf} $0 == 1602
      MessageBox MB_OK|MB_ICONINFORMATION "Apple Mobile Device Support installation was cancelled." /SD IDOK
      SetErrorLevel 1602
      Abort
    ${ElseIf} $0 != 0
      MessageBox MB_OK|MB_ICONSTOP "Apple Mobile Device Support could not be installed (code $0).$\r$\n$1" /SD IDOK
      ${If} $0 == "error"
        StrCpy $0 1603
      ${EndIf}
      SetErrorLevel $0
      Abort
    ${EndIf}
  ${EndIf}

  ReadRegStr $0 HKLM "SOFTWARE\WOW6432Node\${WEBVIEW2_KEY}" "pv"
  ${If} $0 == ""
  ${OrIf} $0 == "0.0.0.0"
    ReadRegStr $0 HKCU "Software\${WEBVIEW2_KEY}" "pv"
  ${EndIf}
  ${If} $0 == ""
  ${OrIf} $0 == "0.0.0.0"
    DetailPrint "Downloading and installing the Microsoft Edge WebView2 Runtime..."
    !insertmacro RunSetupHelper install-webview2 $0
    ${If} $0 != 0
      MessageBox MB_OK|MB_ICONSTOP "The Microsoft Edge WebView2 Runtime could not be installed (code $0).$\r$\n$1" /SD IDOK
      SetErrorLevel 1603
      Abort
    ${EndIf}
  ${EndIf}

  SetOutPath "$INSTDIR"
  ${If} ${FileExists} "$INSTDIR\${APP}"
    ; Tauri's single-instance window exists even when the main window is closed.
    FindWindow $WasRunning "${ID}-sic" "${ID}-siw"
    ExecWait '"$INSTDIR\${APP}" --exit'
  ${EndIf}
  File "/oname=${APP}.new" "${PAYLOAD}\${APP}"
  ${ForEach} $0 30 1 - 1
    System::Call 'kernel32::MoveFileExW(w "$INSTDIR\${APP}.new", w "$INSTDIR\${APP}", i 9) i.r1'
    ${If} $1 != 0
      ${ExitFor}
    ${EndIf}
    ${If} $0 == 1
      Delete "$INSTDIR\${APP}.new"
      MessageBox MB_OK|MB_ICONSTOP "Close ${PRODUCT} and run setup again." /SD IDOK
      SetErrorLevel 1603
      Abort
    ${EndIf}
    Sleep 100
  ${Next}
  File "${PAYLOAD}\THIRD-PARTY-NOTICES.txt"
  File "${PAYLOAD}\Rust-standard-library.html"
  WriteUninstaller "$INSTDIR\Uninstall.exe"

  CreateShortCut "$SMPROGRAMS\${PRODUCT}.lnk" "$INSTDIR\${APP}"
  WriteRegStr HKCU "${RUN_KEY}" "AirPhotoPC" '"$INSTDIR\${APP}" --background'
  WriteRegStr HKCU "${AUMID_KEY}" "DisplayName" "${PRODUCT}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayName" "${PRODUCT}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayIcon" "$INSTDIR\${APP}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoRepair" 1
SectionEnd

; Scripts use Uninstall.exe /S _?=<install folder> to wait for the real exit code,
; then delete the uninstaller and its folder on success.
Section "Uninstall"
  SetRegView 64
  ExecWait '"$INSTDIR\${APP}" --exit'
  ${ForEach} $0 30 1 - 1
    Delete "$INSTDIR\${APP}"
    ${IfNot} ${FileExists} "$INSTDIR\${APP}"
      ${ExitFor}
    ${EndIf}
    IntCmp $0 1 uninstallFailed
    Sleep 100
  ${Next}
  ${ForEach} $0 50 1 - 1
    ; rd removes junctions and symlinks without following them.
    nsExec::Exec '"$SYSDIR\cmd.exe" /d /c rd /s /q "$LOCALAPPDATA\${ID}"'
    Pop $1
    ${IfNot} ${FileExists} "$LOCALAPPDATA\${ID}\*.*"
      ${ExitFor}
    ${EndIf}
    IntCmp $0 1 uninstallFailed
    Sleep 200
  ${Next}
  DeleteRegValue HKCU "${RUN_KEY}" "AirPhotoPC"
  DeleteRegKey HKCU "${AUMID_KEY}"
  Delete "$SMPROGRAMS\${PRODUCT}.lnk"
  Delete "$INSTDIR\THIRD-PARTY-NOTICES.txt"
  Delete "$INSTDIR\Rust-standard-library.html"
  DeleteRegKey HKCU "${UNINSTALL_KEY}"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
  Return

  uninstallFailed:
    MessageBox MB_OK|MB_ICONSTOP "Close ${PRODUCT} and run the uninstaller again." /SD IDOK
    SetErrorLevel 1603
    Abort
SectionEnd
