' ============================================================
'  Index-Translate local proxy - SILENT launcher (no window)
'  Launches the watchdog via the system python launcher so it is
'  path-agnostic (no hardcoded interpreter path). The watchdog
'  keeps the proxy alive and restarts it if it ever dies, and
'  is what gets registered for autostart.
' ============================================================
Option Explicit
Dim WshShell, fso, scriptDir, py, logOut, logErr, cmd, nativeExe
Set WshShell = CreateObject("WScript.Shell")
Set fso = CreateObject("Scripting.FileSystemObject")
scriptDir = fso.GetParentFolderName(WScript.ScriptFullName)

py = "py"          ' Windows Python launcher (resolves any installed python)
If WshShell.Run("cmd /c where py >nul 2>&1", 0, True) <> 0 Then py = "python"

nativeExe = scriptDir & "\index-translate-proxy.exe"
If Not fso.FileExists(nativeExe) Then nativeExe = scriptDir & "\target\release\index-translate-proxy.exe"
If Not fso.FileExists(nativeExe) Then nativeExe = scriptDir & "\target\debug\index-translate-proxy.exe"
logOut = scriptDir & "\proxy.out.log"
logErr = scriptDir & "\proxy.err.log"

' Prefer the packaged native program, then fall back to the legacy Python watchdog.
If fso.FileExists(nativeExe) Then
  cmd = "%COMSPEC% /c """"" & nativeExe & """ serve > """ & logOut & """ 2> """ & logErr & """"
Else
  py = "py"
  If WshShell.Run("cmd /c where py >nul 2>&1", 0, True) <> 0 Then py = "python"
  cmd = "%COMSPEC% /c """"" & py & """ """ & scriptDir & "\watchdog.py"" > """ & logOut & """ 2> """ & logErr & """"
End If

WshShell.Run cmd, 0, False
Set WshShell = Nothing
