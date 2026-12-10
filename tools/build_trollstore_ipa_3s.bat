@echo off
chcp 65001 >nul
setlocal
set "ROOT=%~dp0.."
set "GODOT=U:\anti\yz\tools\godot\Godot_v4.3-stable_win64_console.exe"
set "SHELL_ZIP=%ROOT%\build\ios\YamitsukiYandere_Shell.zip"
set "PCK_OUT=%ROOT%\build\ios\YamitsukiYandere_iOS.pck"
set "IPA_OUT=%ROOT%\build\ios\YamitsukiYandere_TrollStore.ipa"
set "REPORT_OUT=%ROOT%\reports\ipa_report.json"

if not exist "%SHELL_ZIP%" (
    echo [ERROR] 未找到母包壳文件: "%SHELL_ZIP%"
    echo 请先从 GitHub Actions 下载 YamitsukiYandere_Shell.zip 放入 build\ios\ 目录。
    pause
    exit /b 1
)

echo [1/3] 导出并校验 Godot PCK...
python "%ROOT%\tools\package_trollstore_ipa.py" export-pck --godot "%GODOT%" --project "%ROOT%\godot_app" --preset "iOS" --output "%PCK_OUT%"
if errorlevel 1 (
    echo [FAIL] export-pck 失败！
    pause
    exit /b 1
)

echo [2/3] 注入 PCK 并生成 TrollStore .ipa...
python "%ROOT%\tools\package_trollstore_ipa.py" package --app-shell "%SHELL_ZIP%" --pck "%PCK_OUT%" --output "%IPA_OUT%" --entitlements "%ROOT%\Entitlements_TrollStore.plist"
if errorlevel 1 (
    echo [FAIL] package 失败！
    pause
    exit /b 1
)

echo [3/3] 全项硬校验 .ipa 并生成报告...
python "%ROOT%\tools\package_trollstore_ipa.py" verify-ipa --ipa "%IPA_OUT%" --icon "%ROOT%\godot_app\assets\icons\app_icon.png" --report "%REPORT_OUT%"
if errorlevel 1 (
    echo [FAIL] verify-ipa 失败！
    pause
    exit /b 1
)

echo.
echo [SUCCESS] 3 秒热打包完成: "%IPA_OUT%"
pause
exit /b 0
