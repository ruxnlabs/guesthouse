@echo off
rem SPDX-License-Identifier: MIT
setlocal EnableExtensions DisableDelayedExpansion
for %%V in (KK_KOSM_MESH KK_KOSM_RAY_QUERY KK_KOSM_ATOMIC64_LOCKS KK_KOSM_R64_IMAGE KOSM_QUEUES) do set "%%V="
set "failed=0"
set "total=0"
for %%S in (unset 0 1) do (
    set "KK_KOSM_RT_PIPELINE=%%S"
    if "%%S"=="unset" set "KK_KOSM_RT_PIPELINE="
    call :probe %%S unset
)
set "KK_KOSM_RT_PIPELINE="
set "KK_KOSM_RAY_QUERY=0"
call :probe unset 0
echo Parity summary: %total% runs, %failed% failed
if %failed% neq 0 exit /b 1
exit /b 0

:probe
for %%A in (arm64 x64 x86) do (
    set /a total+=1 >nul
    echo Testing %%A with KK_KOSM_RT_PIPELINE=%1 KK_KOSM_RAY_QUERY=%2
    "%~dp0vkprobe-%%A.exe" --direct --parity || set /a failed+=1 >nul
)
exit /b 0
