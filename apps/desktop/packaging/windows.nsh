; Lets other devices send to this PC. The installer runs as administrator, so
; the app can add its own firewall rule (and drop it on uninstall).
!macro NSIS_HOOK_POSTINSTALL
  DetailPrint "Allowing EchoSync through the Windows firewall"
  ExecWait '"$INSTDIR\${MAINBINARYNAME}.exe" --allow-firewall' $0
  ${If} $0 <> 0
    DetailPrint "The firewall rule was not added; EchoSync will offer it when receiving"
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  ExecWait '"$INSTDIR\${MAINBINARYNAME}.exe" --remove-firewall'
!macroend
