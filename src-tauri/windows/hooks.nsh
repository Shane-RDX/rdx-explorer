; Uninstalling must never leave Windows pointing folders / drives / Win+E at a deleted exe.
; Runs before the files are removed, while rdx-explorer.exe still exists.
!macro NSIS_HOOK_PREUNINSTALL
  ExecWait '"$INSTDIR\rdx-explorer.exe" --unregister-default'
!macroend
