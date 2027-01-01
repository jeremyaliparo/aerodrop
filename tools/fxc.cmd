@echo off
set "FXC=C:\tools\winsdk-nuget\cpp\c\bin\10.0.26100.0\x64\fxc.exe"
if not exist "%FXC%" set "FXC=fxc.exe"
"%FXC%" %*
exit /b %ERRORLEVEL%
