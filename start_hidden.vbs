' ============================================================
'  Index-Translate local proxy startup launcher
'  Keeps the native proxy alive and restarts it after an exit.
'  Python watchdog remains available for the legacy engine.
' ============================================================
Option Explicit
Dim WshShell, fso, scriptDir, py, logOut, logErr, cmd, nativeExe
Dim configPath, argumentIndex, args, showConsole, windowStyle
Set WshShell = CreateObject("WScript.Shell")
Set fso = CreateObject("Scripting.FileSystemObject")
scriptDir = fso.GetParentFolderName(WScript.ScriptFullName)
Set args = WScript.Arguments
showConsole = False
For argumentIndex = 0 To args.Count - 1
  Select Case LCase(args(argumentIndex))
    Case "--config"
      If argumentIndex + 1 < args.Count Then configPath = args(argumentIndex + 1)
    Case "--visible"
      showConsole = True
    Case "--silent"
      showConsole = False
  End Select
Next
windowStyle = 0
If showConsole Then windowStyle = 1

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
    WshShell.Run cmd, windowStyle, True
    WScript.Sleep 5000
  Loop
Else
  py = "py"
  If WshShell.Run("cmd /c where py >nul 2>&1", 0, True) <> 0 Then py = "python"
  cmd = "%COMSPEC% /c """"" & py & """ """ & scriptDir & "\watchdog.py"" > """ & logOut & """ 2> """ & logErr & """"
  WshShell.Run cmd, windowStyle, False
End If
Set WshShell = Nothing
