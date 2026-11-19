; RDX Explorer installer hooks.
;
; Updating: the Win+E helper (a windowless "rdx-explorer.exe --win-e-agent") keeps the exe in use,
; and older uninstallers switched "Replace File Explorer" off. So before anything is replaced or
; uninstalled, a temporary copy of the NEW exe runs `--prepare-update`: it remembers which
; switches are on, stops the helper and closes any open RDX Explorer window, waiting until each
; has really exited (the uninstaller deletes the exe straight after closing the app, too early). After the new files are in, `--finish-update` turns those
; switches back on for the installed exe and restarts the helper. Cancelling the installer does
; the same, so nothing is left switched off.
;
; The new exe is used because the installed one may be an older version that doesn't know these
; arguments (it would just open a window).

; This file is included before the generated script's defines, so name the exe by its own path.
!define RDX_NEW_EXE "${__FILEDIR__}\..\target\release\rdx-explorer.exe"
!define RDX_TMP_EXE "$PLUGINSDIR\rdx-explorer-update.exe"

!define MUI_CUSTOMFUNCTION_GUIINIT RdxGuiInit
!define MUI_CUSTOMFUNCTION_ABORT RdxAbort

Var RdxPrepared

Function RdxPrepare
  ${If} $RdxPrepared != 1
    StrCpy $RdxPrepared 1
    InitPluginsDir
    File "/oname=${RDX_TMP_EXE}" "${RDX_NEW_EXE}"
    ExecWait '"${RDX_TMP_EXE}" --prepare-update'
  ${EndIf}
FunctionEnd

; Before the "already installed" page, which may run the old uninstaller.
Function RdxGuiInit
  Call RdxPrepare
FunctionEnd

; Cancelled: put the switches back on the copy that's still installed.
Function RdxAbort
  ${If} $RdxPrepared = 1
  ${AndIf} ${FileExists} "$INSTDIR\rdx-explorer.exe"
    ExecWait '"${RDX_TMP_EXE}" --finish-update "$INSTDIR\rdx-explorer.exe"'
  ${EndIf}
FunctionEnd

; Silent installs (/S) have no GUI init, so prepare here too (does nothing if already done).
!macro NSIS_HOOK_PREINSTALL
  Call RdxPrepare
!macroend

!macro NSIS_HOOK_POSTINSTALL
  ExecWait '"$INSTDIR\rdx-explorer.exe" --finish-update "$INSTDIR\rdx-explorer.exe"'
!macroend

; Uninstalling must never leave Windows pointing folders / drives / Win+E at a deleted exe.
; Runs before the files are removed, while rdx-explorer.exe still exists. During an update it
; leaves the switches alone (the installer saved them) and only waits for the Win+E helper to quit.
!macro NSIS_HOOK_PREUNINSTALL
  ExecWait '"$INSTDIR\rdx-explorer.exe" --unregister-default'
!macroend
