' Index-Translate login-start launcher and process supervisor.
Option Explicit

Dim shell, fileSystem, scriptDirectory, executablePath, logDirectory
Dim logOutput, logError, configPath, arguments, index, showConsole, windowStyle, command

Set shell = CreateObject("WScript.Shell")
Set fileSystem = CreateObject("Scripting.FileSystemObject")
scriptDirectory = fileSystem.GetParentFolderName(WScript.ScriptFullName)
Set arguments = WScript.Arguments
showConsole = False

For index = 0 To arguments.Count - 1
  Select Case LCase(arguments(index))
    Case "--config"
      If index + 1 < arguments.Count Then configPath = arguments(index + 1)
    Case "--visible"
      showConsole = True
    Case "--silent"
      showConsole = False
  End Select
Next

executablePath = scriptDirectory & "\index-translate-proxy.exe"
If Not fileSystem.FileExists(executablePath) Then WScript.Quit 1

logDirectory = shell.ExpandEnvironmentStrings("%LOCALAPPDATA%") & "\Bilibili"
If Not fileSystem.FolderExists(logDirectory) Then fileSystem.CreateFolder logDirectory
logDirectory = logDirectory & "\IndexTranslateProxy"
If Not fileSystem.FolderExists(logDirectory) Then fileSystem.CreateFolder logDirectory
logOutput = logDirectory & "\proxy.out.log"
logError = logDirectory & "\proxy.err.log"

windowStyle = 0
If showConsole Then windowStyle = 1
command = "%COMSPEC% /d /s /c """"" & executablePath & """ serve"
If configPath <> "" Then command = command & " --config """ & configPath & """"
command = command & " >> """ & logOutput & """ 2>> """ & logError & """"

Do
  shell.Run command, windowStyle, True
  WScript.Sleep 5000
Loop
