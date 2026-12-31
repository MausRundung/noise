; Noise JD - native Rust microphone denoiser. Installs the app for the current
; user and, when missing, the signed VB-CABLE virtual audio driver (machine-wide).
; One UAC prompt; no admin rights needed to run the app afterwards.
Unicode true
ManifestDPIAware true

!include "MUI2.nsh"
!include "FileFunc.nsh"
!include "LogicLib.nsh"

!define PRODUCT_NAME "Noise JD"
!define PRODUCT_VERSION "0.2.0"
!define PRODUCT_PUBLISHER "Jansky Design"
!define PRODUCT_EXE "NoiseJD.exe"
!define UNINST_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\NoiseJD"
!define SOURCE_EXE "..\..\..\target\release\NoiseJD.exe"

Name "${PRODUCT_NAME}"
OutFile "..\..\..\dist\NoiseJD-${PRODUCT_VERSION}-setup.exe"
InstallDir "$LOCALAPPDATA\Programs\Noise JD"
InstallDirRegKey HKCU "${UNINST_KEY}" "InstallLocation"
RequestExecutionLevel admin
SetCompressor /SOLID lzma
SetCompressorDictSize 32
Icon "..\assets\noisejd.ico"
UninstallIcon "..\assets\noisejd.ico"

VIProductVersion "0.2.0.0"
VIAddVersionKey "ProductName" "${PRODUCT_NAME}"
VIAddVersionKey "CompanyName" "${PRODUCT_PUBLISHER}"
VIAddVersionKey "FileDescription" "${PRODUCT_NAME} Setup"
VIAddVersionKey "FileVersion" "${PRODUCT_VERSION}"
VIAddVersionKey "ProductVersion" "${PRODUCT_VERSION}"
VIAddVersionKey "LegalCopyright" "Copyright (c) 2026 ${PRODUCT_PUBLISHER}"

!define MUI_ABORTWARNING
!define MUI_ICON "..\assets\noisejd.ico"
!define MUI_UNICON "..\assets\noisejd.ico"
!define MUI_WELCOMEPAGE_TITLE "Install ${PRODUCT_NAME} ${PRODUCT_VERSION}"
!define MUI_WELCOMEPAGE_TEXT "Live microphone noise suppression with three built-in models (Small, Medium, Large) and the virtual microphone included.$\r$\n$\r$\nUpdating keeps your settings, recordings and extra models. The running app is closed during the update.$\r$\n$\r$\nIncludes the VB-CABLE virtual audio driver by VB-Audio Software (www.vb-cable.com). VB-CABLE is donationware - all participations are welcome.$\r$\n$\r$\nThe app runs as a normal user; installing the audio driver needs administrator rights once. VB-CABLE needs a restart after a fresh installation."

!define MUI_FINISHPAGE_RUN "$INSTDIR\${PRODUCT_EXE}"
!define MUI_FINISHPAGE_RUN_TEXT "Start ${PRODUCT_NAME}"
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "English"
!insertmacro MUI_LANGUAGE "German"

Var CableInstalled

Function .onInit
  StrCpy $INSTDIR "$LOCALAPPDATA\Programs\Noise JD"
  InitPluginsDir
FunctionEnd

; A fresh VB-CABLE install only takes effect after a restart.
Function .onGUIEnd
  ${If} $CableInstalled == "1"
    ${IfNot} ${Silent}
      MessageBox MB_ICONINFORMATION|MB_OK "VB-CABLE has been installed. Restart Windows to finish enabling the Noise JD virtual microphone."
    ${EndIf}
  ${EndIf}
FunctionEnd

Section "Install"
  ExecWait 'taskkill /F /IM ${PRODUCT_EXE}'
  Sleep 1200

  SetOutPath "$INSTDIR"
  File "/oname=${PRODUCT_EXE}" "${SOURCE_EXE}"
  File "..\assets\noisejd.ico"
  File "..\..\..\THIRD_PARTY_NOTICES.md"
  File "..\..\..\LICENSE"
  File "/oname=VB-CABLE-readme.txt" "vendor\cable\readme.txt"
  WriteUninstaller "$INSTDIR\Uninstall.exe"

  ; VB-CABLE is distributed AS IS with attribution, under VB-Audio's
  ; donationware distribution policy (vb-audio.com/Services/licensing.htm).
  ; It is skipped when an earlier VB-CABLE installation is already present.
  IfFileExists "$PROGRAMFILES64\VB\CABLE\VBCABLE_Setup_x64.exe" cable_done
  IfFileExists "$PROGRAMFILES\VB\CABLE\VBCABLE_Setup_x64.exe" cable_done
  DetailPrint "Installing the VB-CABLE virtual audio driver"
  SetOutPath "$PLUGINSDIR\cable"
  File /r "vendor\cable\*.*"
  ExecWait '"$PLUGINSDIR\cable\VBCABLE_Setup_x64.exe" -i -h' $0
  DetailPrint "VB-CABLE setup exit code: $0"
  StrCpy $CableInstalled "1"
  SetOutPath "$INSTDIR"
cable_done:

  CreateDirectory "$SMPROGRAMS\${PRODUCT_NAME}"
  CreateShortCut "$SMPROGRAMS\${PRODUCT_NAME}\${PRODUCT_NAME}.lnk" "$INSTDIR\${PRODUCT_EXE}" "" "$INSTDIR\noisejd.ico" 0
  CreateShortCut "$SMPROGRAMS\${PRODUCT_NAME}\Uninstall ${PRODUCT_NAME}.lnk" "$INSTDIR\Uninstall.exe"
  CreateShortCut "$DESKTOP\${PRODUCT_NAME}.lnk" "$INSTDIR\${PRODUCT_EXE}" "" "$INSTDIR\noisejd.ico" 0

  WriteRegStr HKCU "${UNINST_KEY}" "DisplayName" "${PRODUCT_NAME}"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayVersion" "${PRODUCT_VERSION}"
  WriteRegStr HKCU "${UNINST_KEY}" "Publisher" "${PRODUCT_PUBLISHER}"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayIcon" "$INSTDIR\noisejd.ico,0"
  WriteRegStr HKCU "${UNINST_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINST_KEY}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegStr HKCU "${UNINST_KEY}" "QuietUninstallString" '"$INSTDIR\Uninstall.exe" /S'
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoRepair" 1

  ; Deliberately no Run entry: "Start with Windows" belongs to the app's
  ; toggle, so installing never takes the microphone from another denoiser
  ; without the user asking for it.

  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  IntFmt $0 "0x%08X" $0
  WriteRegDWORD HKCU "${UNINST_KEY}" "EstimatedSize" "$0"
SectionEnd

Section "Uninstall"
  ExecWait 'taskkill /F /IM ${PRODUCT_EXE}'
  Sleep 1200

  Delete "$INSTDIR\${PRODUCT_EXE}"
  Delete "$INSTDIR\noisejd.ico"
  Delete "$INSTDIR\THIRD_PARTY_NOTICES.md"
  Delete "$INSTDIR\LICENSE"
  Delete "$INSTDIR\VB-CABLE-readme.txt"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"

  Delete "$SMPROGRAMS\${PRODUCT_NAME}\${PRODUCT_NAME}.lnk"
  Delete "$SMPROGRAMS\${PRODUCT_NAME}\Uninstall ${PRODUCT_NAME}.lnk"
  RMDir "$SMPROGRAMS\${PRODUCT_NAME}"
  Delete "$DESKTOP\${PRODUCT_NAME}.lnk"

  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "NoiseJD"
  DeleteRegKey HKCU "${UNINST_KEY}"
  ; Settings in %APPDATA%\NoiseJD are intentionally kept. VB-CABLE is left
  ; installed: it is a shared driver other applications may use, and removing
  ; it needs its own setup and a restart.
SectionEnd