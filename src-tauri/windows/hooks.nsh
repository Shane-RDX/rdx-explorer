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

; Before the files are replaced, the installed exe is renamed out of the way. Windows lets a
; running exe be renamed, so even a copy that couldn't be closed (one running as administrator,
; or held open by another program) no longer blocks the update: Tauri's "is it running?" check
; looks for rdx-explorer.exe, which isn't there any more, and the new one is written in its place.
; The old file is deleted at the end, or at the next sign-in if it's still in use.
Var RdxMovedTo

Function RdxMoveOldExe
  Push $0
  StrCpy $RdxMovedTo ""
  ${If} ${FileExists} "$INSTDIR\rdx-explorer.exe"
    System::Call 'kernel32::GetTickCount() i .r0'
    ClearErrors
    Rename "$INSTDIR\rdx-explorer.exe" "$INSTDIR\rdx-explorer.old-$0.exe"
    ${IfNot} ${Errors}
      StrCpy $RdxMovedTo "$INSTDIR\rdx-explorer.old-$0.exe"
    ${EndIf}
  ${EndIf}
  Pop $0
FunctionEnd

Function RdxDeleteOldExes
  Push $0
  Push $1
  FindFirst $0 $1 "$INSTDIR\rdx-explorer.old-*.exe"
  ${DoWhile} $1 != ""
    Delete /REBOOTOK "$INSTDIR\$1"
    FindNext $0 $1
  ${Loop}
  FindClose $0
  Pop $1
  Pop $0
FunctionEnd

; Cancelled: put the switches back on the copy that's still installed.
Function RdxAbort
  ; Renamed but the new exe never arrived: put the old one back.
  ${If} $RdxMovedTo != ""
  ${AndIfNot} ${FileExists} "$INSTDIR\rdx-explorer.exe"
    Rename "$RdxMovedTo" "$INSTDIR\rdx-explorer.exe"
  ${EndIf}
  ${If} $RdxPrepared = 1
  ${AndIf} ${FileExists} "$INSTDIR\rdx-explorer.exe"
    ExecWait '"${RDX_TMP_EXE}" --finish-update "$INSTDIR\rdx-explorer.exe"'
  ${EndIf}
FunctionEnd

; Silent installs (/S) have no GUI init, so prepare here too (does nothing if already done).
!macro NSIS_HOOK_PREINSTALL
  Call RdxPrepare
  Call RdxMoveOldExe
!macroend

!macro NSIS_HOOK_POSTINSTALL
  Call RdxDeleteOldExes
  ExecWait '"$INSTDIR\rdx-explorer.exe" --finish-update "$INSTDIR\rdx-explorer.exe"'
!macroend

; Uninstalling must never leave Windows pointing folders / drives / Win+E at a deleted exe.
; Runs before the files are removed, while rdx-explorer.exe still exists. During an update it
; leaves the switches alone (the installer saved them) and only waits for the Win+E helper to quit.
!macro NSIS_HOOK_PREUNINSTALL
  ExecWait '"$INSTDIR\rdx-explorer.exe" --unregister-default'
!macroend
