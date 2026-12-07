@echo off
setlocal DisableDelayedExpansion
where python.exe >nul 2>&1
if errorlevel 1 goto launcher
python.exe -B "%~dp0package.py" --upload-prompt %*
exit /b %errorlevel%

:launcher
where py.exe >nul 2>&1
if errorlevel 1 (
    echo Python 3 is required to build the Ignite TV package. 1>&2
    exit /b 1
)
py.exe -3 -B "%~dp0package.py" --upload-prompt %*
exit /b %errorlevel%
