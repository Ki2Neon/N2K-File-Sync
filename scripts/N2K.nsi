Unicode true
RequestExecutionLevel user
SetCompressor /SOLID lzma
AllowSkipFiles off
ManifestSupportedOS all

!include "MUI2.nsh"
!include "x64.nsh"
!include "WordFunc.nsh"

; Compile from the distribution directory so only the selected binary is packaged.
!cd "..\dist"
!ifndef APP_EXE
  !define APP_EXE "n2k.exe"
!endif
!getdllversion "${APP_EXE}" V_
!define VERSION "${V_1}.${V_2}.${V_3}"
!define APPDIR "$LOCALAPPDATA\Programs\N2K"
!define ARP "Software\Microsoft\Windows\CurrentVersion\Uninstall\N2K"
!define RUN "Software\Microsoft\Windows\CurrentVersion\Run"

Name "N2K ${VERSION}"
OutFile "N2K-${VERSION}-x64-Setup.exe"
InstallDir "${APPDIR}"
VIProductVersion "${VERSION}.${V_4}"
VIAddVersionKey "ProductName" "N2K"
VIAddVersionKey "FileDescription" "N2K Setup"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "ProductVersion" "${VERSION}"
VIAddVersionKey "LegalCopyright" "N2K"

!define MUI_ICON "..\crates\app\assets\n2k.ico"
!define MUI_UNICON "..\crates\app\assets\n2k.ico"
!define MUI_WELCOMEPAGE_TEXT "N2K ${VERSION} をこのユーザー用にインストールします。$\r$\n$\r$\nインストール先$\r$\n$INSTDIR$\r$\n$\r$\n旧版の使用中は、転送完了後にタスクトレイから「N2K を終了」を選んでください。別の場所から移行する場合は、終了前に旧版の自動起動をオフにしてください。"
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_INSTFILES
!define MUI_FINISHPAGE_RUN "$INSTDIR\n2k.exe"
!define MUI_FINISHPAGE_RUN_NOTCHECKED
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "Japanese"

Function .onInit
  ${Unless} ${RunningX64}
    MessageBox MB_OK|MB_ICONSTOP "N2K には Windows x64 が必要です。" /SD IDOK
    Abort
  ${EndUnless}
  StrCpy $INSTDIR "${APPDIR}"
  SetRegView 64
  ReadRegStr $0 HKCU "${ARP}" "DisplayVersion"
  ${If} $0 != ""
    ${VersionCompare} $0 "${VERSION}" $1
    ${If} $1 == 1
      MessageBox MB_OK|MB_ICONSTOP "新しいバージョンの N2K が既にインストールされています。" /SD IDOK
      Abort
    ${EndIf}
  ${EndIf}
FunctionEnd

Section "N2K"
  SetShellVarContext current
  SetRegView 64
  SetOutPath "$INSTDIR"
  File "/oname=n2k.exe" "${APP_EXE}"
  ClearErrors
  WriteUninstaller "$INSTDIR\Uninstall.exe"
  CreateShortcut "$SMPROGRAMS\N2K.lnk" "$INSTDIR\n2k.exe"
  WriteRegStr HKCU "${ARP}" "DisplayName" "N2K"
  WriteRegStr HKCU "${ARP}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${ARP}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${ARP}" "DisplayIcon" "$INSTDIR\n2k.exe"
  WriteRegStr HKCU "${ARP}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegDWORD HKCU "${ARP}" "NoModify" 1
  WriteRegDWORD HKCU "${ARP}" "NoRepair" 1
  IfErrors 0 +2
    Abort "ショートカットまたはアンインストール情報を登録できませんでした。"
SectionEnd

Section "Uninstall"
  SetShellVarContext current
  SetRegView 64
  StrCpy $INSTDIR "${APPDIR}"
  ReadRegStr $0 HKCU "${ARP}" "InstallLocation"
  ${If} $0 != $INSTDIR
    Abort "N2K のインストール先を確認できませんでした。"
  ${EndIf}
  ClearErrors
  Delete "$INSTDIR\n2k.exe"
  IfErrors 0 +2
    Abort "N2K を削除できません。タスクトレイから「N2K を終了」を選んで再実行してください。"
  ReadRegStr $0 HKCU "${RUN}" "N2K"
  ${If} $0 == '"$INSTDIR\n2k.exe" --tray'
    DeleteRegValue HKCU "${RUN}" "N2K"
  ${EndIf}
  Delete "$SMPROGRAMS\N2K.lnk"
  DeleteRegKey HKCU "${ARP}"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
SectionEnd
