; NSIS hooks (bundle.windows.nsis.installerHooks).

!macro NSIS_HOOK_PREINSTALL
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

!macro NSIS_HOOK_PREUNINSTALL
  ; "Delete the application data" means settings in most programs. Here it is
  ; the mail itself, and with POP3 the only copy of it. It is never deleted
  ; from here: whoever wants that is told where it is.
  ${If} $DeleteAppDataCheckboxState = 1
    StrCpy $DeleteAppDataCheckboxState 0
    MessageBox MB_OK|MB_ICONINFORMATION "信件沒有刪除，因為這台電腦上的可能是唯一一份。確定不要的話，請自己刪除這個資料夾：$\r$\n$LOCALAPPDATA\${BUNDLEID}$\r$\n$\r$\nEmail Anda tidak dihapus, karena mungkin hanya ada di komputer ini. Jika memang tidak diperlukan, hapus sendiri folder di atas.$\r$\n$\r$\nYour mail was not deleted: this computer may hold the only copy. If you are sure, delete the folder above yourself." /SD IDOK
  ${EndIf}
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
