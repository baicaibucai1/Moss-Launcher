; Tauri derives installation and uninstall keys from the product name.
; Only adopt the previous default installation with matching registration.
!macro NSIS_HOOK_PREINSTALL
  ${If} $INSTDIR == "$LOCALAPPDATA\${PRODUCTNAME}"
  ${AndIf} $CmdLineInstallDir == ""
    ReadRegStr $0 HKCU "${MANUPRODUCTKEY}" ""
    ReadRegStr $1 HKCU "Software\Mossbridge\Mossbridge" ""
    ReadRegStr $2 HKCU "${WINDOWSUNINSTKEY}\Mossbridge" "MainBinaryName"
    ReadRegStr $3 HKCU "${WINDOWSUNINSTKEY}\Mossbridge" "InstallLocation"
    ${If} $0 == ""
    ${AndIf} $1 == "$LOCALAPPDATA\Mossbridge"
    ${AndIf} $2 == "${MAINBINARYNAME}.exe"
    ${AndIf} $3 == '"$1"'
    ${AndIf} ${FileExists} "$1\$2"
      StrCpy $INSTDIR "$1"
      SetOutPath "$INSTDIR"
    ${EndIf}
  ${EndIf}
!macroend

!macro MossRenameShortcut folder
  !insertmacro IsShortcutTarget "${folder}\Mossbridge.lnk" "$INSTDIR\${MAINBINARYNAME}.exe"
  Pop $ShortcutTargetMatches
  ${If} $ShortcutTargetMatches = 1
    !insertmacro IsShortcutTarget "${folder}\${PRODUCTNAME}.lnk" "$INSTDIR\${MAINBINARYNAME}.exe"
    Pop $ShortcutTargetMatches
    ${If} $ShortcutTargetMatches = 1
      Delete "${folder}\Mossbridge.lnk"
    ${ElseIfNot} ${FileExists} "${folder}\${PRODUCTNAME}.lnk"
      Rename "${folder}\Mossbridge.lnk" "${folder}\${PRODUCTNAME}.lnk"
    ${EndIf}
  ${EndIf}
!macroend

!macro NSIS_HOOK_POSTINSTALL
  ; Retire the old entry only after the new uninstaller is registered in place.
  ReadRegStr $0 HKCU "${UNINSTKEY}" "InstallLocation"
  ReadRegStr $1 HKCU "${WINDOWSUNINSTKEY}\Mossbridge" "InstallLocation"
  ReadRegStr $2 HKCU "${WINDOWSUNINSTKEY}\Mossbridge" "MainBinaryName"
  ${If} $0 == '"$INSTDIR"'
  ${AndIf} $1 == $0
  ${AndIf} $2 == "${MAINBINARYNAME}.exe"
  ${AndIf} ${FileExists} "$INSTDIR\uninstall.exe"
    !insertmacro MossRenameShortcut "$SMPROGRAMS"
    !insertmacro MossRenameShortcut "$DESKTOP"
    DeleteRegKey HKCU "${WINDOWSUNINSTKEY}\Mossbridge"
    DeleteRegValue HKCU "Software\Mossbridge\Mossbridge" ""
    DeleteRegKey /ifempty HKCU "Software\Mossbridge\Mossbridge"
    DeleteRegKey /ifempty HKCU "Software\Mossbridge"
  ${EndIf}
!macroend
