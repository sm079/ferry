; Extra installer steps for Ferry (Tauri NSIS hooks).
;
; The installer runs as administrator (per-machine install), so it can let Ferry through the
; Windows firewall once, instead of Windows asking the first time the iPhone connects. It also
; starts Ferry with Windows; Ferry's Settings can turn that off.

; No "Create desktop shortcut" box on the finish page: Ferry lives in the tray and starts with
; Windows, and the Start menu has it.
!macro NSIS_HOOK_PREFINISHPAGE
  !undef MUI_FINISHPAGE_SHOWREADME
  !undef MUI_FINISHPAGE_SHOWREADME_TEXT
  !undef MUI_FINISHPAGE_SHOWREADME_FUNCTION
!macroend

!macro NSIS_HOOK_POSTINSTALL
  nsExec::Exec 'netsh advfirewall firewall delete rule name="Ferry" program="$INSTDIR\Ferry.exe"'
  nsExec::Exec 'netsh advfirewall firewall add rule name="Ferry" dir=in action=allow program="$INSTDIR\Ferry.exe" enable=yes profile=private,public'
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "Ferry" '"$INSTDIR\Ferry.exe"'
!macroend

; Uninstalling leaves nothing behind but the synced folder (the user's own files): the firewall
; rule, the start-up entry and the name notifications show go; ticking "delete the application
; data" also removes the settings, pairings and log in %APPDATA%\Ferry.
!macro NSIS_HOOK_POSTUNINSTALL
  ${If} $UpdateMode <> 1
    nsExec::Exec 'netsh advfirewall firewall delete rule name="Ferry" program="$INSTDIR\Ferry.exe"'
    DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "Ferry"
    DeleteRegKey HKCU "Software\Classes\AppUserModelId\app.ferry.windows"
    ${If} $DeleteAppDataCheckboxState = 1
      SetShellVarContext current
      RmDir /r "$APPDATA\Ferry"
    ${EndIf}
  ${EndIf}
!macroend
