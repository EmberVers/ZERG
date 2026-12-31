<#
.SYNOPSIS
Builds ZERG-Setup.exe and ZERG-Update.json in the output directory.
.DESCRIPTION
Upload both files from the same build as public assets of the matching stable
vX.Y.Z release. One-click updates require ZERG-Update.json to verify the installer.
#>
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
if ($LASTEXITCODE -or $version -notmatch '^\d+\.\d+\.\d+$' -or $version -ne ([version]$version).ToString()) {throw "Invalid runtime"}
$versionFile = Join-Path $Output "Version.cs"
[IO.File]::WriteAllText($versionFile,('[assembly:System.Reflection.AssemblyVersion("' + $version + '.0")]'))
$icon = Join-Path $PSScriptRoot "ZERG.ico"
$options = @("/nologo","/optimize+","/platform:x64","/codepage:65001","/warnaserror+",
    "/win32icon:$icon","/resource:$icon,ZERG.ico",
    "/r:System.Drawing.dll","/r:System.Windows.Forms.dll","/r:System.Web.Extensions.dll",
    "/r:Microsoft.CSharp.dll","/r:Microsoft.VisualBasic.dll","/resource:$Binary,zerg.exe",
    "/resource:$repo\docs\sidebar-repeat.md,sidebar-repeat.md",
    "/resource:$repo\docs\sidebar-ack.js,sidebar-ack.js",$versionFile)
$options += @('Program.cs','Tray.cs','TrayMenu.cs','Releases.cs','Installer.cs') | ForEach-Object {Join-Path $PSScriptRoot $_}
$setup = Join-Path $Output "ZERG-Setup.exe"
& $compiler /target:winexe "/out:$setup" "/resource:$repo\LICENSE,ZERG-LICENSE.txt" @options
if ($LASTEXITCODE) {throw "Tray build failed"}

$setupFile = Get-Item -LiteralPath $setup
if ($setupFile.Length -le 0 -or $setupFile.Length -gt 256MB) {throw "Invalid installer size"}
$setupHash = Get-FileHash -LiteralPath $setup -Algorithm SHA256
$manifest = [ordered]@{
    tag_name = "v$version"
    prerelease = $false
    draft = $false
    assets = [object[]]@(
        [ordered]@{
            name = $setupFile.Name
            size = [long]$setupFile.Length
            digest = "sha256:" + $setupHash.Hash.ToLowerInvariant()
        }
    )
}
$json = ConvertTo-Json -InputObject $manifest -Depth 4
[IO.File]::WriteAllText((Join-Path $Output "ZERG-Update.json"), $json, [Text.UTF8Encoding]::new($false))

if ($Test) {
    $testExe = Join-Path $Output "TrayTest.exe"
    & $compiler /target:exe /main:TrayTest "/out:$testExe" @options (Join-Path $PSScriptRoot "TrayTest.cs")
    if ($LASTEXITCODE) {throw "Test build failed"}
    & $testExe
    if ($LASTEXITCODE) {throw "Tray test failed"}
}
$setupHash
