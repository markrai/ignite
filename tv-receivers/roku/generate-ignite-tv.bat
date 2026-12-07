@echo off
rem Builds the Ignite TV Roku package and offers a prompted sideload (asks before replacing an app).
rem Pass --zip-only to skip the prompt.
setlocal DisableDelayedExpansion
set "MODE=--upload-prompt"
if "%~1"=="--zip-only" set "MODE="
where python.exe >nul 2>&1
if errorlevel 1 goto launcher
python.exe -B "%~dp0package.py" %MODE%
exit /b %errorlevel%

:launcher
where py.exe >nul 2>&1
if errorlevel 1 (
    echo Python 3 is required to build the Ignite TV package. 1>&2
    exit /b 1
)
py.exe -3 -B "%~dp0package.py" %MODE%
exit /b %errorlevel%
