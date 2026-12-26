; SPDX-License-Identifier: GPL-3.0-or-later
; Rust Link NSIS installer (pure-Rust Windows x64 companion, zero Qt/C++ deps).

Unicode true
ManifestDPIAware true
SetCompressor /SOLID zlib

!include "MUI2.nsh"
!include "x64.nsh"
!include "LogicLib.nsh"

!ifndef VERSION
  !define VERSION "0.1.0"
!endif
!ifndef STAGE
  !define STAGE "..\..\target\stage"
!endif
!ifndef ICON
  !define ICON "..\..\assets\rustlink.ico"
!endif
!ifndef OUTFILE
  !define OUTFILE "..\..\target\package\RustLink-${VERSION}-x64-setup.exe"
!endif

!define APP_NAME "Rust Link"
!define APP_EXE "rustlink.exe"
!define SHELL_DLL "rustlink_shellmenu.dll"
!define SHELL_CLSID "{9c4e72a1-3b68-4f1d-8d05-712c9a6f4b3e}"
!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\RustLink"
!define FIREWALL_RULE "Rust Link"

Name "${APP_NAME}"
OutFile "${OUTFILE}"
InstallDir "$PROGRAMFILES64\RustLink"
InstallDirRegKey HKLM "Software\RustLink" "InstallDir"
RequestExecutionLevel admin
SilentUnInstall silent
ShowInstDetails nevershow
ShowUninstDetails nevershow
Icon "${ICON}"
UninstallIcon "${ICON}"

VIProductVersion "${VERSION}.0"
VIAddVersionKey "ProductName" "${APP_NAME}"
VIAddVersionKey "FileDescription" "${APP_NAME} Installer"
VIAddVersionKey "CompanyName" "Rust Link Contributors"
VIAddVersionKey "LegalCopyright" "GPL-3.0-or-later"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "ProductVersion" "${VERSION}"

!define MUI_ICON "${ICON}"
!define MUI_UNICON "${ICON}"
!define MUI_FINISHPAGE_RUN "$INSTDIR\${APP_EXE}"
!define MUI_FINISHPAGE_RUN_TEXT "Launch ${APP_NAME} now"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "English"

Function .onInit
  SetRegView 64
  ${IfNot} ${RunningX64}
    MessageBox MB_ICONSTOP "${APP_NAME} requires 64-bit Windows." /SD IDOK
    Abort
  ${EndIf}
FunctionEnd

Section "Rust Link" SecMain
  SectionIn RO
  SetShellVarContext all

  ; Stop any running copy cleanly before overwriting binaries.
  nsExec::Exec /TIMEOUT=5000 'taskkill /F /IM ${APP_EXE}'
  Pop $0

  SetOutPath "$INSTDIR"
  File "${STAGE}\${APP_EXE}"
  File "${STAGE}\${SHELL_DLL}"
  File "${STAGE}\rustlink.ico"

  ; Start Menu shortcut
  CreateDirectory "$SMPROGRAMS\${APP_NAME}"
  CreateShortcut "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}" "" "$INSTDIR\rustlink.ico" 0
  CreateShortcut "$SMPROGRAMS\${APP_NAME}\Uninstall ${APP_NAME}.lnk" "$INSTDIR\uninstall.exe" "" "$INSTDIR\rustlink.ico" 0

  ; Official rustlink_shellmenu.dll COM registration
  WriteRegStr HKLM "Software\Classes\CLSID\${SHELL_CLSID}" "" "Send with ${APP_NAME}"
  WriteRegStr HKLM "Software\Classes\CLSID\${SHELL_CLSID}\InprocServer32" "" "$INSTDIR\${SHELL_DLL}"
  WriteRegStr HKLM "Software\Classes\CLSID\${SHELL_CLSID}\InprocServer32" "ThreadingModel" "Apartment"

  ; Windows 10 direct top-level File Explorer right-click menu ("Send with Rust Link")
  WriteRegStr HKLM "Software\Classes\*\shell\RustLink" "" "Send with ${APP_NAME}"
  WriteRegStr HKLM "Software\Classes\*\shell\RustLink" "Icon" "$INSTDIR\${APP_EXE},0"
  WriteRegStr HKLM "Software\Classes\*\shell\RustLink\command" "" '"$INSTDIR\${APP_EXE}" --send "%1"'
  WriteRegStr HKLM "Software\Classes\Directory\shell\RustLink" "" "Send with ${APP_NAME}"
  WriteRegStr HKLM "Software\Classes\Directory\shell\RustLink" "Icon" "$INSTDIR\${APP_EXE},0"
  WriteRegStr HKLM "Software\Classes\Directory\shell\RustLink\command" "" '"$INSTDIR\${APP_EXE}" --send "%1"'

  ; Install metadata & Add/Remove Programs entry
  WriteRegStr HKLM "Software\RustLink" "InstallDir" "$INSTDIR"
  WriteUninstaller "$INSTDIR\uninstall.exe"
  WriteRegStr HKLM "${UNINSTALL_KEY}" "DisplayName" "${APP_NAME}"
  WriteRegStr HKLM "${UNINSTALL_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKLM "${UNINSTALL_KEY}" "Publisher" "Rust Link Contributors"
  WriteRegStr HKLM "${UNINSTALL_KEY}" "DisplayIcon" "$INSTDIR\rustlink.ico"
  WriteRegStr HKLM "${UNINSTALL_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegDWORD HKLM "${UNINSTALL_KEY}" "NoModify" 1
  WriteRegDWORD HKLM "${UNINSTALL_KEY}" "NoRepair" 1

  ; Windows Firewall rule (allows LAN mDNS + QUIC + LocalSend)
  nsExec::Exec /TIMEOUT=5000 'netsh advfirewall firewall delete rule name="${FIREWALL_RULE}"'
  Pop $0
  nsExec::Exec /TIMEOUT=5000 'netsh advfirewall firewall add rule name="${FIREWALL_RULE}" dir=in action=allow program="$INSTDIR\${APP_EXE}" enable=yes profile=private,public'
  Pop $0
SectionEnd

Section "Uninstall"
  SetRegView 64
  SetShellVarContext all
  nsExec::Exec /TIMEOUT=5000 'taskkill /F /IM ${APP_EXE}'
  Pop $0
  nsExec::Exec /TIMEOUT=5000 'netsh advfirewall firewall delete rule name="${FIREWALL_RULE}"'
  Pop $0

  ; Remove Explorer menu & COM entries
  DeleteRegKey HKLM "Software\Classes\*\shell\RustLink"
  DeleteRegKey HKLM "Software\Classes\Directory\shell\RustLink"
  DeleteRegKey HKLM "Software\Classes\CLSID\${SHELL_CLSID}"
  DeleteRegKey HKCU "Software\Classes\*\shell\RustLink"
  DeleteRegKey HKCU "Software\Classes\Directory\shell\RustLink"
  DeleteRegKey HKCU "Software\RustLink\SendMenu"
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "RustLink"

  Delete "$INSTDIR\${APP_EXE}"
  Delete "$INSTDIR\${SHELL_DLL}"
  Delete "$INSTDIR\rustlink.ico"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"

  Delete "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\Uninstall ${APP_NAME}.lnk"
  RMDir "$SMPROGRAMS\${APP_NAME}"

  DeleteRegKey HKLM "${UNINSTALL_KEY}"
  DeleteRegKey HKLM "Software\RustLink"
SectionEnd
