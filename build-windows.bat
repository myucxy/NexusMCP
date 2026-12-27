@echo off
chcp 65001 >nul
setlocal
cd /d "%~dp0"

echo ========================================================
echo   NexusMCP 一键测试、编译与打包工具
echo ========================================================
echo.

if not exist "%~dp0build-windows.ps1" (
    echo [错误] 未找到同目录下的 build-windows.ps1，请将本文件放在项目根目录后双击运行。
    echo.
    pause
    exit /b 1
)

powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0build-windows.ps1"
if errorlevel 1 (
    echo.
    echo [失败] 构建或测试未通过，请查看上方报错信息。
    echo.
    pause
    exit /b 1
)

echo.
echo [成功] 发布包已生成在 dist\nexus-mcp-win64.zip
echo 按任意键打开 dist 目录并退出...
pause >nul
if exist "%~dp0dist" start "" "%~dp0dist"
endlocal
