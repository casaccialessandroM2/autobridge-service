; AutoBridge Service — hook installer NSIS (gira come Amministratore).
; 1) Rimuove eventuali regole di BLOCCO create da Windows se al primo avvio
;    qualcuno ha premuto "Annulla" nel popup del firewall (prevalgono sui permessi).
; 2) Consente il PROGRAMMA in ingresso su tutti i profili (nessun popup, vale
;    anche se si cambiano le porte nelle impostazioni).
; 3) Apre comunque le porte ISTA standard (TCP 6801 / UDP 6811).

!macro NSIS_HOOK_POSTINSTALL
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name=all program="$INSTDIR\${MAINBINARYNAME}.exe"'
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="AutoBridge Service"'
  nsExec::ExecToLog 'netsh advfirewall firewall add rule name="AutoBridge Service" dir=in action=allow program="$INSTDIR\${MAINBINARYNAME}.exe" profile=any enable=yes'
  nsExec::ExecToLog 'netsh advfirewall firewall add rule name="AutoBridge Service" dir=out action=allow program="$INSTDIR\${MAINBINARYNAME}.exe" profile=any enable=yes'
  nsExec::ExecToLog 'netsh advfirewall firewall add rule name="AutoBridge Service" dir=in action=allow protocol=TCP localport=6801 profile=any enable=yes'
  nsExec::ExecToLog 'netsh advfirewall firewall add rule name="AutoBridge Service" dir=in action=allow protocol=UDP localport=6811 profile=any enable=yes'
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="AutoBridge Service"'
!macroend
