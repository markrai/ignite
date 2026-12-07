@echo off
setlocal DisableDelayedExpansion
call "%~dp0tv-receivers\roku\generate-ignite-tv.bat" %*
exit /b %errorlevel%
