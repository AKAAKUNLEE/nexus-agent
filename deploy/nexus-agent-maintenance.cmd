@echo off
rem NexusAgent Windows 计划任务样例（M6-C）：每日健康巡检 + 在线备份 + 过期数据清理
rem 用法：schtasks /Create /TN "NexusAgent Daily Maintenance" /TR "\"C:\path\deploy\nexus-agent-maintenance.cmd\"" /SC DAILY /ST 03:00 /RU SYSTEM
rem 退出码：doctor 0=正常 1=警告 2=错误；脚本把每行 JSON 报告追加到 maintenance.log。

setlocal
set "NEXUS_HOME=C:\Program Files\NexusAgent"
set "NEXUS_DB=%NEXUS_HOME%\data\nexus.db"
set "NEXUS_BACKUP_DIR=%NEXUS_HOME%\data\backups"
set "NEXUS_LOG=%NEXUS_HOME%\data\maintenance.log"
set "NEXUS_BIN=%NEXUS_HOME%\nexus-server.exe"

if not exist "%NEXUS_BACKUP_DIR%" mkdir "%NEXUS_BACKUP_DIR%"

echo [%DATE% %TIME%] doctor >> "%NEXUS_LOG%"
"%NEXUS_BIN%" doctor --db "%NEXUS_DB%" --json >> "%NEXUS_LOG%" 2>&1
set "DOCTOR_RC=%ERRORLEVEL%"
if not "%DOCTOR_RC%"=="0" echo [%DATE% %TIME%] doctor exit=%DOCTOR_RC% >> "%NEXUS_LOG%"

echo [%DATE% %TIME%] backup >> "%NEXUS_LOG%"
"%NEXUS_BIN%" backup --out "%NEXUS_BACKUP_DIR%\nexus-%DATE:/=-%.db" --db "%NEXUS_DB%" >> "%NEXUS_LOG%" 2>&1

echo [%DATE% %TIME%] gc dry-run >> "%NEXUS_LOG%"
"%NEXUS_BIN%" gc --older-than-days 90 --dry-run --db "%NEXUS_DB%" >> "%NEXUS_LOG%" 2>&1

rem 如需真正清理，去掉下一行 rem；先确认 dry-run 报告符合预期。
rem "%NEXUS_BIN%" gc --older-than-days 90 --db "%NEXUS_DB%" >> "%NEXUS_LOG%" 2>&1

exit /b %DOCTOR_RC%
