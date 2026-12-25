@echo off
REM Build Pipatab: bundle the web client, then compile the Rust server.

if not exist node_modules (
    echo Installing web build tools...
    call npm install --no-audit --no-fund
    if %ERRORLEVEL% neq 0 exit /b 1
)

echo Typechecking client...
call npx tsc --noEmit
if %ERRORLEVEL% neq 0 exit /b 1

echo Bundling client...
call npm run --silent build
if %ERRORLEVEL% neq 0 exit /b 1

set PIPATAB_VERSION=dev
for /f "delims=" %%v in ('git describe --tags --always --dirty 2^>nul') do set PIPATAB_VERSION=%%v

echo Building server %PIPATAB_VERSION%...
cargo build --release --locked
if %ERRORLEVEL% neq 0 exit /b 1

copy /y target\release\Pipatab.exe Pipatab.exe >nul
if %ERRORLEVEL% neq 0 (
    echo Could not replace Pipatab.exe - is it still running?
    exit /b 1
)

echo Build complete: Pipatab.exe (%PIPATAB_VERSION%)
