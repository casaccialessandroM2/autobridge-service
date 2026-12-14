; AutoBridge Service — hook installer NSIS.
; Apre nel firewall di Windows le porte usate da ISTA verso il tunnel,
; così l'app funziona su qualunque PC senza configurazioni manuali.

!macro NSIS_HOOK_POSTINSTALL
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="AutoBridge Service"'
  nsExec::ExecToLog 'netsh advfirewall firewall add rule name="AutoBridge Service" dir=in action=allow protocol=TCP localport=6801 profile=any enable=yes'
  nsExec::ExecToLog 'netsh advfirewall firewall add rule name="AutoBridge Service" dir=in action=allow protocol=UDP localport=6811 profile=any enable=yes'
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="AutoBridge Service"'
!macroend
