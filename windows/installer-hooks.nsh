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

!macro NSIS_HOOK_POSTUNINSTALL
  nsExec::Exec 'netsh advfirewall firewall delete rule name="Ferry" program="$INSTDIR\Ferry.exe"'
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "Ferry"
!macroend
