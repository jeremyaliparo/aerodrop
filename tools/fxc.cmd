@echo off
setlocal EnableDelayedExpansion
set "FXC=C:\tools\winsdk-nuget\cpp\c\bin\10.0.26100.0\x64\fxc.exe"
if not exist "!FXC!" (
  for /f "delims=" %%D in ('dir /b /ad /o-n "%ProgramFiles(x86)%\Windows Kits\10\bin\10.*" 2^>nul') do (
    if not exist "!FXC!" if exist "%ProgramFiles(x86)%\Windows Kits\10\bin\%%D\x64\fxc.exe" (
      set "FXC=%ProgramFiles(x86)%\Windows Kits\10\bin\%%D\x64\fxc.exe"
    )
  )
)
if not exist "!FXC!" set "FXC=fxc.exe"
"!FXC!" %*
exit /b %ERRORLEVEL%
