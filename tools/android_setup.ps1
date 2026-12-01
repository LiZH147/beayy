$ErrorActionPreference = "Stop"
$sdk = "D:\Private\Program\android-sdk"
$dl  = "D:\Private\Program\android-sdk\dl"
New-Item -ItemType Directory -Force -Path $sdk, $dl | Out-Null

# 1. command line tools
$zip = Join-Path $dl "cmdline-tools.zip"
if (-not (Test-Path $zip)) {
  "下载 commandline-tools ..."
  curl.exe -L --retry 3 -o $zip "https://dl.google.com/android/repository/commandlinetools-win-11076708_latest.zip"
}
"zip size: " + (Get-Item $zip).Length

$tmp = Join-Path $dl "x"
if (-not (Test-Path (Join-Path $sdk "cmdline-tools\latest\bin\sdkmanager.bat"))) {
  if (Test-Path $tmp) { Remove-Item $tmp -Recurse -Force }
  Expand-Archive -Path $zip -DestinationPath $tmp -Force
  New-Item -ItemType Directory -Force -Path (Join-Path $sdk "cmdline-tools") | Out-Null
  Move-Item (Join-Path $tmp "cmdline-tools") (Join-Path $sdk "cmdline-tools\latest")
}

$env:ANDROID_HOME = $sdk
$env:ANDROID_SDK_ROOT = $sdk
$sdkm = Join-Path $sdk "cmdline-tools\latest\bin\sdkmanager.bat"
"== sdkmanager 版本 =="
& $sdkm --version

"== 接受许可 =="
$yes = @("y") * 60
$yes | & $sdkm --sdk_root=$sdk --licenses 2>&1 | Select-Object -Last 3

"== 安装包 =="
& $sdkm --sdk_root=$sdk "platform-tools" "platforms;android-33" "build-tools;34.0.0" "ndk;26.3.11579264" 2>&1 | Select-Object -Last 14

"== rust target =="
& "$env:USERPROFILE\.cargo\bin\rustup.exe" target add aarch64-linux-android x86_64-linux-android

"== 结果 =="
Get-ChildItem $sdk -Name
if (Test-Path (Join-Path $sdk "ndk")) { Get-ChildItem (Join-Path $sdk "ndk") -Name }
"ALLDONE"