param([string]$Output, [string]$Binary, [switch]$Test)
$ErrorActionPreference = "Stop"
$repo = Split-Path $PSScriptRoot -Parent
if (!$Output) { $Output = Join-Path (Split-Path $repo -Parent) "Local/package" }
[void][IO.Directory]::CreateDirectory($Output)
$Output = (Get-Item -LiteralPath $Output).FullName
if (!$Binary) {
    if (!$env:CARGO_ENCODED_RUSTFLAGS -and !$env:RUSTFLAGS) { $env:CARGO_ENCODED_RUSTFLAGS = "--remap-path-prefix=$HOME\.cargo=cargo" }
    if (!$env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR = Join-Path (Split-Path $repo -Parent) "Local/target" }
    cargo build --manifest-path (Join-Path $repo "Cargo.toml") --release --locked
    if ($LASTEXITCODE) {throw "cargo build failed"}
    $Binary = Join-Path $env:CARGO_TARGET_DIR "release/zerg.exe"
}
$Binary = (Get-Item -LiteralPath $Binary).FullName
$compiler = Join-Path $env:WINDIR "Microsoft.NET\Framework64\v4.0.30319\csc.exe"
$version = (& $Binary --home (Join-Path $Output "smoke") --session build call zerg_info "{}" | ConvertFrom-Json).version
if ($LASTEXITCODE -or $version -notmatch '^\d+\.\d+\.\d+$') {throw "Invalid runtime"}
$versionFile = Join-Path $Output "Version.cs"
[IO.File]::WriteAllText($versionFile,('[assembly:System.Reflection.AssemblyVersion("' + $version + '.0")]'))
$options = @("/nologo","/optimize+","/platform:x64","/codepage:65001","/warnaserror+",
    "/r:System.Drawing.dll","/r:System.Windows.Forms.dll","/r:System.Web.Extensions.dll",
    "/r:Microsoft.CSharp.dll","/r:Microsoft.VisualBasic.dll","/resource:$Binary,zerg.exe",$versionFile)
$options += @('Program.cs','Tray.cs','Releases.cs','Installer.cs') | ForEach-Object {Join-Path $PSScriptRoot $_}
$setup = Join-Path $Output "ZERG-Setup.exe"
& $compiler /target:winexe "/out:$setup" @options
if ($LASTEXITCODE) {throw "Tray build failed"}
if ($Test) {
    $testExe = Join-Path $Output "TrayTest.exe"
    & $compiler /target:exe /main:TrayTest "/out:$testExe" @options (Join-Path $PSScriptRoot "TrayTest.cs")
    if ($LASTEXITCODE) {throw "Test build failed"}
    & $testExe
    if ($LASTEXITCODE) {throw "Tray test failed"}
}
Get-FileHash -LiteralPath $setup -Algorithm SHA256
