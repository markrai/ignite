@echo off
setlocal EnableExtensions
set "SCRIPT_DIR=%~dp0"
cd /d "%SCRIPT_DIR%..\.."

rem Ignite Kindle external release packager (standalone profile).
rem Usage:
rem   scripts\kindle\package-release.bat
rem   scripts\kindle\package-release.bat --version 0.9.8
rem   scripts\kindle\package-release.bat --skip-build
rem   scripts\kindle\package-release.bat --out-root target\package\kindle-0.9.8
rem The output directory must not exist or must be empty (never reused).

set "VERSION="
set "SKIP_BUILD="
set "OUT_ROOT="

:parse
if "%~1"=="" goto run
if /i "%~1"=="--version" (
  if "%~2"=="" (
    echo package-release: --version requires a value
    exit /b 2
  )
  set "VERSION=%~2"
  shift
  shift
  goto parse
)
if /i "%~1"=="--out-root" (
  if "%~2"=="" (
    echo package-release: --out-root requires a value
    exit /b 2
  )
  set "OUT_ROOT=%~2"
  shift
  shift
  goto parse
)
if /i "%~1"=="--skip-build" (
  set "SKIP_BUILD=1"
  shift
  goto parse
)
echo package-release: unknown argument %~1
echo usage: scripts\kindle\package-release.bat [--version X.Y.Z] [--out-root DIR] [--skip-build]
exit /b 2

:run
set "PS_ARGS="
if defined VERSION set PS_ARGS=%PS_ARGS% -Version "%VERSION%"
if defined OUT_ROOT set PS_ARGS=%PS_ARGS% -OutRoot "%OUT_ROOT%"
if defined SKIP_BUILD set PS_ARGS=%PS_ARGS% -SkipBuild
powershell -NoProfile -ExecutionPolicy Bypass -File "%SCRIPT_DIR%package-release.ps1" %PS_ARGS%
set "ERR=%ERRORLEVEL%"
if not "%ERR%"=="0" (
  echo package-release: failed with exit %ERR%
  exit /b %ERR%
)
exit /b 0
