@echo off
chcp 65001 >nul
setlocal

set "GODOT_EXE=U:\anti\yz\tools\godot\Godot_v4.3-stable_win64_console.exe"
set "PROJECT_DIR=U:\anti\yz\projects\YamitsukiYandere_iOS\godot_app"
set "LOG_FILE=%~dp0godot_jump_story.log"

if not exist "%GODOT_EXE%" (
    echo [ERROR] 未找到 Godot 4.3 可执行文件: %GODOT_EXE%
    pause
    exit /b 1
)

set "RAW_GAME_DIR=U:\anti\yz\raw_games\1"
echo 正在直跳主线剧情 seen1000.sdt...
"%GODOT_EXE%" --path "%PROJECT_DIR%" --resolution 1280x720 --log-file "%LOG_FILE%" -- --game-dir "%RAW_GAME_DIR%" --debug-bridge --script seen1000.sdt
set "RC=%ERRORLEVEL%"
if not "%RC%"=="0" (
    echo [WARN] 进程退出码: %RC%，请查看日志: %LOG_FILE%
    pause
)
exit /b %RC%
