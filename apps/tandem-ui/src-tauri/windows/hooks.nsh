; Tandem NSIS installer hooks (inserted by the Tauri bundler; see
; docs/dev/install-windows.md). tandemd.exe and tandemw.exe are copied to $INSTDIR as sidecars.
;
; - Before copying and before uninstalling: the agent and the `tandem.exe` of $INSTDIR (an AI session's
;   `tandem mcp`) are stopped, or they would leave the .exe files locked. Before copying, it also waits
;   for the files to be free and aborts if not; after copying, it checks that tandem and tandemd are
;   the installer's version (T-383). The in-app updater (passive, $UpdateMode = 1) runs the same hooks.
; - On install: `tandemd --install` registers tandemw.exe (a scheduled task with the highest
;   privileges if there is an administrator, otherwise HKCU\...\Run); then the agent is
;   started so as not to wait for the next login. No config is installed: the agent
;   generates it on startup with the monitors it detects (T-082).
; - With an administrator, `--install` also refreshes the secure desktop service (T-027) if it
;   is installed, and `--uninstall` removes it. The service lives in its own folder
;   (%ProgramFiles%\Tandem Service), so stopping the user's agent never touches it.
; - On uninstall (not on an update): `tandemd --uninstall` removes the autostart. The
;   user's data (%APPDATA%\Tandem) is deleted only if the delete-data checkbox is ticked; the
;   checkbox says that keeping the data keeps the pairing (T-345, windows/English.nsh and Spanish.nsh).

!macro TANDEM_STOP_AGENT
  ; The launcher first (it waits for the agent) and then the agent. Only this user's processes.
  nsis_tauri_utils::KillProcessCurrentUser "tandemw.exe"
  Pop $R0
  nsis_tauri_utils::KillProcessCurrentUser "tandemd.exe"
  Pop $R0
  ; tandem.exe (CLI and MCP server, T-383): an AI session keeps `tandem mcp` alive and it locks the
  ; file, so the update left an old tandem.exe next to a new agent. It is not killed by name (a
  ; `tandem.exe` from another folder is not ours): only those whose path is inside $INSTDIR.
  ; The path comes from Win32_Process: NSIS is 32-bit, so its powershell.exe is too, and from there
  ; Get-Process cannot read the path of a 64-bit process (it comes back empty).
  System::Call 'kernel32::SetEnvironmentVariable(t "TANDEM_INSTDIR", t "$INSTDIR")i.r0'
  nsExec::ExecToLog `powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "$$d=$$env:TANDEM_INSTDIR.TrimEnd('\')+'\'; Get-CimInstance Win32_Process | Where-Object { $$_.Name -eq 'tandem.exe' -and $$_.ExecutablePath -and $$_.ExecutablePath.StartsWith($$d,[StringComparison]::OrdinalIgnoreCase) } | ForEach-Object { Stop-Process -Id $$_.ProcessId -Force -ErrorAction SilentlyContinue }; exit 0"`
  Pop $R0
  Sleep 500
!macroend

; Waits (20 s) until the four executables of $INSTDIR can be opened for writing, that is, until
; nobody holds them. If one stays locked the install is aborted: a half update (new agent, old
; CLI, protocol mismatch) is worse than no update (T-383). On each round it stops again any
; process running from $INSTDIR (one may have been started after TANDEM_STOP_AGENT), and on
; failure it names the processes that still run from there.
!macro TANDEM_WAIT_UNLOCK
  System::Call 'kernel32::SetEnvironmentVariable(t "TANDEM_INSTDIR", t "$INSTDIR")i.r0'
  nsExec::ExecToStack `powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "$$d=$$env:TANDEM_INSTDIR; $$pre=$$d.TrimEnd('\')+'\'; $$end=(Get-Date).AddSeconds(20); do { $$ours=@(Get-CimInstance Win32_Process | Where-Object { $$_.ExecutablePath -and $$_.Name -ne 'uninstall.exe' -and $$_.ExecutablePath.StartsWith($$pre,[StringComparison]::OrdinalIgnoreCase) }); $$ours | ForEach-Object { Stop-Process -Id $$_.ProcessId -Force -ErrorAction SilentlyContinue }; $$bad=@(); foreach($$n in 'tandem.exe','tandemd.exe','tandemw.exe','tandem-ui.exe'){ $$p=Join-Path $$d $$n; if(Test-Path -LiteralPath $$p){ try{ $$f=[IO.File]::Open($$p,'Open','ReadWrite','None'); $$f.Dispose() }catch{ $$bad+=$$n } } }; if($$bad.Count -eq 0){ exit 0 }; Start-Sleep -Milliseconds 500 } while((Get-Date) -lt $$end); Write-Output ('locked: '+($$bad -join ', ')+'; running: '+(($$ours | ForEach-Object { $$_.Name+' '+$$_.ProcessId }) -join ', ')); exit 1"`
  Pop $R0
  Pop $R1
  ${If} $R0 != 0
    DetailPrint "Files in use: $R1"
    ; Silent mode shows nothing: the reason is left in %TEMP% for whoever ran it (and CI).
    FileOpen $R2 "$TEMP\tandem-install-error.txt" w
    FileWrite $R2 "Files in use: $R1"
    FileClose $R2
    ${IfNot} ${Silent}
      MessageBox MB_ICONSTOP|MB_OK "Tandem could not be installed because a program is still using its files ($R1). Close the AI sessions or terminals that use tandem, and run the installer again."
    ${EndIf}
    SetErrorLevel 5
    Abort "Files in use: $R1"
  ${EndIf}
!macroend

; After copying: the CLI and the agent must be the version of this installer (T-383). If the
; copy of any of them was skipped, the install fails instead of ending with mixed versions.
!macro TANDEM_VERIFY_VERSIONS
  System::Call 'kernel32::SetEnvironmentVariable(t "TANDEM_INSTDIR", t "$INSTDIR")i.r0'
  System::Call 'kernel32::SetEnvironmentVariable(t "TANDEM_EXPECTED", t "${VERSION}")i.r0'
  nsExec::ExecToStack `powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "$$bad=@(); foreach($$n in 'tandem','tandemd'){ $$o=(& (Join-Path $$env:TANDEM_INSTDIR ($$n+'.exe')) --version 2>&1 | Out-String).Trim(); if($$o -ne ($$n+' '+$$env:TANDEM_EXPECTED)){ $$bad+=($$n+': '+$$o) } }; if($$bad.Count -eq 0){ exit 0 }; Write-Output ($$bad -join '; '); exit 1"`
  Pop $R0
  Pop $R1
  ${If} $R0 != 0
    DetailPrint "Mixed versions: $R1"
    ; Silent mode shows nothing: the reason is left in %TEMP% for whoever ran it (and CI).
    FileOpen $R2 "$TEMP\tandem-install-error.txt" w
    FileWrite $R2 "Mixed versions: $R1"
    FileClose $R2
    ${IfNot} ${Silent}
      MessageBox MB_ICONSTOP|MB_OK "The installation is incomplete: some files were not updated to ${VERSION} ($R1). Close the programs that use Tandem and run the installer again."
    ${EndIf}
    SetErrorLevel 6
    Abort "Mixed versions: $R1"
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREINSTALL
  !insertmacro TANDEM_STOP_AGENT
  !insertmacro TANDEM_WAIT_UNLOCK
!macroend

!macro NSIS_HOOK_POSTINSTALL
  !insertmacro TANDEM_VERIFY_VERSIONS
  DetailPrint "Registering tandemd to start at login"
  nsExec::ExecToLog '"$INSTDIR\tandemd.exe" --install'
  Pop $R0
  ${If} $R0 != 0
    DetailPrint "tandemd --install failed (code $R0)"
    ${IfNot} ${Silent}
      MessageBox MB_ICONEXCLAMATION|MB_OK "Could not register tandemd to start automatically (code $R0). Run $\"$INSTDIR\tandemd.exe$\" --install to see the error."
    ${EndIf}
  ${Else}
    Exec '"$INSTDIR\tandemw.exe"'
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  !insertmacro TANDEM_STOP_AGENT
  ; On an update the new installer registers the autostart again.
  ${If} $UpdateMode <> 1
    nsExec::ExecToLog '"$INSTDIR\tandemd.exe" --uninstall'
    Pop $R0
  ${EndIf}
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  ${If} $DeleteAppDataCheckboxState = 1
  ${AndIf} $UpdateMode <> 1
    SetShellVarContext current
    RmDir /r "$APPDATA\Tandem"
  ${EndIf}
!macroend
