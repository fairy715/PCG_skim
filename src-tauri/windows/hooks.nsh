; NSIS hooks (bundle.windows.nsis.installerHooks).

!macro NSIS_HOOK_PREINSTALL
  ; 1.0.59: a copy installed from the MSI (per machine, Program Files) is
  ; updated by IT pushing the next MSI, never by this per-user installer —
  ; that would put a second copy beside it. From 1.0.59 such a copy doesn't
  ; self-update at all, but builds before it still hand their update to us.
  ; So: an update run (/UPDATE) with no per-user copy yet, while an MSI copy
  ; exists, came from that MSI copy. Start it back up and change nothing.
  ; The MSI records where it went in InstallDir; Program Files is its default.
  Push $R0
  ${If} $UpdateMode = 1
  ${AndIfNot} ${FileExists} "$INSTDIR\${MAINBINARYNAME}.exe"
    ReadRegStr $R0 HKCU "Software\${MANUFACTURER}\${PRODUCTNAME}" "InstallDir"
    ${If} $R0 == ""
      StrCpy $R0 "$PROGRAMFILES64\${PRODUCTNAME}"
    ${EndIf}
    ${If} ${FileExists} "$R0\${MAINBINARYNAME}.exe"
      Exec '"$R0\${MAINBINARYNAME}.exe"'
      Quit
    ${EndIf}
  ${EndIf}
  Pop $R0

  ; 1.0.41 renamed "PCG Mail" to "Shiba Mail". The install folder and the
  ; uninstall entry are keyed by the product name, so without this the new
  ; build would land beside the old one. Remove the old copy silently, the
  ; same way the stock template removes an older version. A silent uninstall
  ; keeps the app data (same identifier), so mail, accounts and settings stay.
  Push $R0
  Push $R1
  ReadRegStr $R0 HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\PCG Mail" "InstallLocation"
  StrCpy $R1 $R0 1
  ${If} $R1 == '"'
    StrCpy $R0 $R0 "" 1
    StrCpy $R0 $R0 -1
  ${EndIf}
  ${If} $R0 != ""
  ${AndIf} ${FileExists} "$R0\uninstall.exe"
    ExecWait '"$R0\uninstall.exe" /S _?=$R0'
    Delete "$R0\uninstall.exe"
    RMDir "$R0"
    ; The old uninstaller took its shortcuts with it, and an update run
    ; (/UPDATE) skips making new ones — treat this as a first install so
    ; the Start menu and desktop shortcuts come back under the new name.
    StrCpy $UpdateMode 0
  ${EndIf}
  Pop $R1
  Pop $R0
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  ; The app registers its toast identity and URL scheme at runtime
  ; (notify::register_aumid / register_url_scheme); the stock uninstaller
  ; doesn't know about those keys or the icon it drops.
  DeleteRegKey HKCU "Software\Classes\AppUserModelId\com.pcg.mail"
  DeleteRegKey HKCU "Software\Classes\pcgmail"
  Delete "$PROFILE\.pcgmail\notify-icon.png"
  RMDir "$PROFILE\.pcgmail"
!macroend
