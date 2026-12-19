@echo off
REM ============================================================
REM  Index-Translate local proxy - interactive TUI
REM  Use the native executable for the full management interface.
REM ============================================================
SETLOCAL
SET SCRIPT_DIR=%~dp0
CD /D "%SCRIPT_DIR%"

SET "NATIVEEXE=%SCRIPT_DIR%index-translate-proxy.exe"
IF NOT EXIST "%NATIVEEXE%" SET "NATIVEEXE=%SCRIPT_DIR%target\release\index-translate-proxy.exe"
IF NOT EXIST "%NATIVEEXE%" SET "NATIVEEXE=%SCRIPT_DIR%target\debug\index-translate-proxy.exe"
IF EXIST "%NATIVEEXE%" GOTO NATIVE

SET PYEXE=py
%PYEXE% --version >nul 2>&1
IF ERRORLEVEL 1 SET PYEXE=python
%PYEXE% --version >nul 2>&1
IF ERRORLEVEL 1 GOTO NO_RUNTIME

%PYEXE% proxy.py serve %*
ENDLOCAL
GOTO :EOF

:NATIVE
"%NATIVEEXE%" menu %*
ENDLOCAL
GOTO :EOF

:NO_RUNTIME
echo [ERROR] Native executable and Python runtime were not found.
echo Download the Windows release to use the TUI, or install Python 3.8+ for legacy mode.
ENDLOCAL
EXIT /B 1
