' ============================================================
'  Index-Translate local proxy - SILENT launcher (no window)
'  Keeps the native proxy alive and restarts it after an exit.
'  Python watchdog remains available for the legacy engine.
' ============================================================
Option Explicit
Dim WshShell, fso, scriptDir, py, logOut, logErr, cmd, nativeExe
Dim configPath, argumentIndex, args
Set WshShell = CreateObject("WScript.Shell")
Set fso = CreateObject("Scripting.FileSystemObject")
scriptDir = fso.GetParentFolderName(WScript.ScriptFullName)
Set args = WScript.Arguments
For argumentIndex = 0 To args.Count - 1
  If LCase(args(argumentIndex)) = "--config" And argumentIndex + 1 < args.Count Then
    configPath = args(argumentIndex + 1)
    Exit For
  End If
Next

nativeExe = scriptDir & "\index-translate-proxy.exe"
If Not fso.FileExists(nativeExe) Then nativeExe = scriptDir & "\target\release\index-translate-proxy.exe"
If Not fso.FileExists(nativeExe) Then nativeExe = scriptDir & "\target\debug\index-translate-proxy.exe"
logOut = scriptDir & "\proxy.out.log"
logErr = scriptDir & "\proxy.err.log"

' Prefer the packaged native program and supervise it so unexpected exits restart.
If fso.FileExists(nativeExe) Then
  cmd = "%COMSPEC% /d /s /c """"" & nativeExe & """ serve"
  If configPath <> "" Then cmd = cmd & " --config """ & configPath & """"
  cmd = cmd & " >> """ & logOut & """ 2>> """ & logErr & """"
  Do
    WshShell.Run cmd, 0, True
    WScript.Sleep 5000
  Loop
Else
  py = "py"
  If WshShell.Run("cmd /c where py >nul 2>&1", 0, True) <> 0 Then py = "python"
  cmd = "%COMSPEC% /c """"" & py & """ """ & scriptDir & "\watchdog.py"" > """ & logOut & """ 2> """ & logErr & """"
  WshShell.Run cmd, 0, False
End If
Set WshShell = Nothing
