# 打包 Android apk：不依赖 Gradle/Android Studio，直接用 SDK 里的 aapt2 / d8 / apksigner。
#   pwsh -File android\build.ps1                 # 只打包
#   pwsh -File android\build.ps1 -Install        # 打完装到连着的手机（adb install -r）
#   pwsh -File android\build.ps1 -Abi x86_64     # 给模拟器打（LDPlayer 之类）
param(
    [string]$Abi = "arm64-v8a",
    [switch]$Install,
    [switch]$SkipRust
)
$ErrorActionPreference = "Stop"

$root = Split-Path -Parent $PSScriptRoot
$sdk  = if ($env:ANDROID_HOME) { $env:ANDROID_HOME } else { "D:\Private\Program\android-sdk" }
if (-not (Test-Path $sdk)) { throw "找不到 Android SDK：$sdk（先跑 tools\android_setup.ps1）" }
$ndk  = (Get-ChildItem "$sdk\ndk" -Directory | Sort-Object Name -Descending | Select-Object -First 1).FullName
$bt   = (Get-ChildItem "$sdk\build-tools" -Directory | Sort-Object Name -Descending | Select-Object -First 1).FullName
$plat = (Get-ChildItem "$sdk\platforms" -Directory | Sort-Object Name -Descending | Select-Object -First 1).FullName
$jar  = Join-Path $plat "android.jar"
$app  = Join-Path $root "android\app"
$out  = Join-Path $root "android\build"
$work = Join-Path $out "tmp"
$ver  = (Select-String -Path (Join-Path $root "Cargo.toml") -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
"SDK   : $sdk"
"NDK   : $ndk"
"bt    : $bt"
"jar   : $jar"
"ver   : $ver"

if (Test-Path $work) { Remove-Item $work -Recurse -Force }
New-Item -ItemType Directory -Force -Path $work, "$work\assets", "$work\classes", "$work\dex", "$work\gen" | Out-Null

$triple = switch ($Abi) {
    "arm64-v8a"   { "aarch64-linux-android" }
    "armeabi-v7a" { "armv7-linux-androideabi" }
    "x86_64"      { "x86_64-linux-android" }
    "x86"         { "i686-linux-android" }
    default { throw "不认识的 ABI：$Abi" }
}
$api = 26

# ---- 1. Rust 交叉编译成 .so ----
if (-not $SkipRust) {
    $tc = Join-Path $ndk "toolchains\llvm\prebuilt\windows-x86_64\bin"
    $clang = Join-Path $tc "clang.exe"
    $up = $triple.ToUpper().Replace("-", "_")
    [Environment]::SetEnvironmentVariable("CARGO_TARGET_${up}_LINKER", $clang, "Process")
    [Environment]::SetEnvironmentVariable("CARGO_TARGET_${up}_RUSTFLAGS", "-C link-arg=--target=$triple$api", "Process")
    # ring（rustls 的加密实现）要编 C/汇编：cc 那套环境变量得给全，两种写法都设，省得踩坑
    foreach ($name in @("CC_$($triple.Replace('-', '_'))", "CC_$triple", "TARGET_CC")) {
        [Environment]::SetEnvironmentVariable($name, $clang, "Process")
    }
    foreach ($name in @("CFLAGS_$($triple.Replace('-', '_'))", "CFLAGS_$triple", "TARGET_CFLAGS", "CARGO_CFLAGS")) {
        [Environment]::SetEnvironmentVariable($name, "--target=$triple$api", "Process")
    }
    foreach ($name in @("AR_$($triple.Replace('-', '_'))", "AR_$triple", "TARGET_AR")) {
        [Environment]::SetEnvironmentVariable($name, (Join-Path $tc "llvm-ar.exe"), "Process")
    }
    [Environment]::SetEnvironmentVariable("CARGO_TARGET_DIR", (Join-Path $root "target"), "Process")
    $env:PATH = "$env:USERPROFILE\.cargo\bin;" + $env:PATH
    "== cargo build --release --target $triple -p beayy-mobile =="
    Push-Location $root
    try { cargo build --release --target $triple -p beayy-mobile } finally { Pop-Location }
    if ($LASTEXITCODE -ne 0) { throw "Rust 交叉编译失败" }
}

$so = Join-Path $root "target\$triple\release\libbeayy_mobile.so"
if (-not (Test-Path $so)) { throw "没找到 $so（先去掉 -SkipRust 重新打包）" }
"so    : $so ($([Math]::Round((Get-Item $so).Length / 1MB, 1)) MB)"

# ---- 2. 网页资源 + shim ----
New-Item -ItemType Directory -Force -Path "$work\assets\ui" | Out-Null
Copy-Item "$root\ui\*" "$work\assets\ui" -Recurse -Force
# 样例数据不进 apk（几百 KB，手机上用不到）
if (Test-Path "$work\assets\ui\mock") { Remove-Item "$work\assets\ui\mock" -Recurse -Force }
if (Test-Path "$work\assets\ui\tools") { Remove-Item "$work\assets\ui\tools" -Recurse -Force }
Copy-Item "$root\android\shim.js" "$work\assets\ui\shim.js" -Force

# ---- 3. 资源 + 清单 → base.apk ----
& "$bt\aapt2.exe" compile --dir "$app\res" -o "$work\res.zip"
if ($LASTEXITCODE -ne 0) { throw "aapt2 compile 失败" }
# 注意：不带 -A。Windows 版 aapt2 打进去的资源路径会写成 assets\ui\app.js（反斜杠），
# 安卓那边 AssetManager.open("ui/app.js") 就打不开。assets 由下面自己按正斜杠塞进 apk
& "$bt\aapt2.exe" link -o "$work\base.apk" -I $jar --manifest "$app\AndroidManifest.xml" `
    --java "$work\gen" --min-sdk-version $api --target-sdk-version 33 `
    --version-code 1 --version-name $ver "$work\res.zip"
if ($LASTEXITCODE -ne 0) { throw "aapt2 link 失败" }

# ---- 4. javac → d8 ----
# 参数老老实实拼成数组再传：内联 @splat 在带引号的路径上会翻车
$srcs = @(Get-ChildItem "$app\java" -Recurse -Filter *.java | ForEach-Object { $_.FullName })
$rjava = @(Get-ChildItem "$work\gen" -Recurse -Filter *.java -ErrorAction SilentlyContinue | ForEach-Object { $_.FullName })
$javac = Join-Path $env:JAVA_HOME "bin\javac.exe"
if (-not (Test-Path $javac)) { $javac = "javac" }
$jargs = @("-encoding", "UTF-8", "--release", "11", "-classpath", $jar, "-d", "$work\classes") + $srcs + $rjava
& $javac @jargs
if ($LASTEXITCODE -ne 0) { throw "javac 失败" }

$classes = @(Get-ChildItem "$work\classes" -Recurse -Filter *.class | ForEach-Object { $_.FullName })
$dargs = @("--release", "--min-api", "$api", "--lib", $jar, "--output", "$work\dex") + $classes
& "$bt\d8.bat" @dargs
if ($LASTEXITCODE -ne 0) { throw "d8 失败" }

# ---- 5. 把 dex 和 .so 塞进 apk ----
Add-Type -AssemblyName System.IO.Compression, System.IO.Compression.FileSystem
Copy-Item "$work\base.apk" "$work\unsigned.apk" -Force
$zip = [System.IO.Compression.ZipFile]::Open("$work\unsigned.apk", "Update")
try {
    function Add-Entry([string]$name, [string]$file, [bool]$store) {
        $old = $zip.GetEntry($name)
        if ($old) { $old.Delete() }
        $level = if ($store) { [System.IO.Compression.CompressionLevel]::NoCompression } else { [System.IO.Compression.CompressionLevel]::Optimal }
        $e = $zip.CreateEntry($name, $level)
        $s = $e.Open()
        $bytes = [System.IO.File]::ReadAllBytes($file)
        $s.Write($bytes, 0, $bytes.Length)
        $s.Close()
    }
    Add-Entry "classes.dex" "$work\dex\classes.dex" $false
    # .so 不压缩，交给 zipalign 按页对齐（Android 会直接从 apk 里 mmap 它）
    Add-Entry "lib/$Abi/libbeayy_mobile.so" $so $true
    # 网页资源：路径一律用正斜杠
    $assetRoot = "$work\assets"
    Get-ChildItem $assetRoot -Recurse -File | ForEach-Object {
        $rel = $_.FullName.Substring($assetRoot.Length + 1).Replace("\", "/")
        Add-Entry "assets/$rel" $_.FullName $false
    }
} finally { $zip.Dispose() }

# ---- 6. zipalign + 签名 ----
& "$bt\zipalign.exe" -p -f 4 "$work\unsigned.apk" "$work\aligned.apk"
if ($LASTEXITCODE -ne 0) { throw "zipalign 失败" }

$ks = Join-Path $root "android\debug.keystore"
if (-not (Test-Path $ks)) {
    $keytool = Join-Path $env:JAVA_HOME "bin\keytool.exe"
    if (-not (Test-Path $keytool)) { $keytool = "keytool" }
    "== 生成调试签名（自己用够了；要上架应用商店得换你自己的 keystore）=="
    & $keytool -genkeypair -keystore $ks -storepass android -keypass android -alias androiddebugkey `
        -keyalg RSA -keysize 2048 -validity 10000 -dname "CN=Android Debug,O=Android,C=US"
}
$apk = Join-Path $out "Beayy-$ver-android-$Abi.apk"
if (Test-Path $apk) { Remove-Item $apk -Force }
& "$bt\apksigner.bat" sign --ks $ks --ks-pass pass:android --key-pass pass:android --out $apk "$work\aligned.apk"
if ($LASTEXITCODE -ne 0) { throw "apksigner 失败" }
& "$bt\apksigner.bat" verify --print-certs $apk | Select-Object -First 3

"APK   : $apk ($([Math]::Round((Get-Item $apk).Length / 1MB, 1)) MB)"

if ($Install) {
    $adb = Join-Path $sdk "platform-tools\adb.exe"
    & $adb devices
    & $adb install -r $apk
}