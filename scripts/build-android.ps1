# Build the LanXfer Android native library (.so) via cargo-ndk and package APK when Gradle is available.
$ErrorActionPreference = "Stop"

$env:JAVA_HOME = "C:\Users\User\AppData\Local\Android\jdk-17"
$env:ANDROID_HOME = "C:\Users\User\AppData\Local\Android\Sdk"
$env:ANDROID_SDK_ROOT = $env:ANDROID_HOME
$env:ANDROID_NDK_HOME = "C:\Users\User\AppData\Local\Android\Sdk\ndk\30.0.16248370"
$env:ANDROID_PLATFORM = "android-36"
$env:ANDROID_JAR = "$env:ANDROID_HOME\platforms\android-36\android.jar"
$cargo = "$env:USERPROFILE\.cargo\bin\cargo.exe"

$root = Split-Path -Parent $PSScriptRoot
$manifest = Join-Path $root "apps\android\Cargo.toml"
$jniLibs = Join-Path $root "apps\android\android\app\src\main\jniLibs"
New-Item -ItemType Directory -Force -Path $jniLibs | Out-Null

Write-Output "Building liblanxfer_android.so (arm64-v8a) via cargo-ndk..."
& $cargo ndk -t arm64-v8a --platform 26 --link-libcxx-shared -o $jniLibs build --release --manifest-path $manifest
if ($LASTEXITCODE -ne 0) { throw "cargo-ndk build failed" }

$soPath = Join-Path $jniLibs "arm64-v8a\liblanxfer_android.so"
Write-Output "Built: $soPath ($([math]::Round((Get-Item $soPath).Length / 1MB, 1)) MB)"

if (Get-Command gradle -ErrorAction SilentlyContinue) {
    Push-Location (Join-Path $root "apps\android\android")
    gradle assembleDebug
    Pop-Location
} else {
    Write-Output "Gradle not found on PATH; native library .so is ready in $jniLibs for APK packaging."
}
