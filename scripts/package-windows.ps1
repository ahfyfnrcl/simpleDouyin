[CmdletBinding()]
param(
    [string]$Tag = "",
    [string]$Target = "",
    [switch]$SkipBuild,
    [switch]$SkipTests,
    [switch]$SkipInstaller
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
Set-Location $RepoRoot

function Resolve-CargoVersion {
    $cargoToml = Get-Content -Path (Join-Path $RepoRoot "Cargo.toml") -Raw
    if ($cargoToml -match '(?m)^version\s*=\s*"([^"]+)"') {
        return $Matches[1].Trim()
    }
    throw "Could not parse package version from Cargo.toml"
}

function Convert-ToFileVersion([string]$RawVersion) {
    $clean = $RawVersion.TrimStart('v', 'V')
    if ($clean -match '^(\d+)\.(\d+)\.(\d+)(?:\.(\d+))?') {
        $rev = if ($Matches[4]) { $Matches[4] } else { "0" }
        return "$($Matches[1]).$($Matches[2]).$($Matches[3]).$rev"
    }
    return "0.1.0.0"
}

function Find-Tool([string]$Name, [string[]]$Candidates) {
    $cmd = Get-Command $Name -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    foreach ($candidate in $Candidates) {
        if ($candidate -and (Test-Path $candidate)) {
            return $candidate
        }
    }
    return $null
}

function Write-Sha256File([string]$FilePath) {
    $hash = (Get-FileHash -Path $FilePath -Algorithm SHA256).Hash.ToLowerInvariant()
    $name = Split-Path -Path $FilePath -Leaf
    $shaPath = "$FilePath.sha256"
    "$hash  $name" | Out-File -FilePath $shaPath -Encoding ascii -NoNewline
    return $shaPath
}

$pkgVersion = Resolve-CargoVersion
if (-not $Tag) {
    $Tag = "v$pkgVersion"
}
$appVersion = $Tag.TrimStart('v', 'V')
$fileVersion = Convert-ToFileVersion $appVersion

Write-Host "Packaging simpleDouyin ($Tag / file version $fileVersion)..."

if (-not $SkipBuild) {
    Get-Process simpleDouyin -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
    try {
        [System.Diagnostics.Process]::GetCurrentProcess().PriorityClass = 'BelowNormal'
    } catch {
        # Ignore if runner restricts priority changes
    }

    if (-not (Get-Command gcc.exe -ErrorAction SilentlyContinue)) {
        $mingwCandidates = @(
            "C:\Users\lin\AppData\Local\Microsoft\WinGet\Packages\BrechtSanders.WinLibs.POSIX.MSVCRT_Microsoft.Winget.Source_8wekyb3d8bbwe\mingw64\bin",
            "C:\msys64\mingw64\bin",
            "C:\mingw64\bin",
            "C:\ProgramData\chocolatey\lib\mingw\tools\install\mingw64\bin"
        )
        $mingw = $mingwCandidates | Where-Object { Test-Path (Join-Path $_ "gcc.exe") } | Select-Object -First 1
        if ($mingw) {
            $env:PATH = "$mingw;$env:PATH"
        }
    }
    $cargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
    if (Test-Path $cargoBin) {
        $env:PATH = "$cargoBin;$env:PATH"
    }

    $targetArgs = @()
    if ($Target) {
        $targetArgs = @("--target", $Target)
    }

    if (-not $SkipTests) {
        Write-Host "Running unit tests..."
        & cargo test @targetArgs -j 2
        if ($LASTEXITCODE -ne 0) { throw "cargo test failed with exit code $LASTEXITCODE" }
    }

    Write-Host "Building release binary..."
    & cargo build --release @targetArgs -j 2
    if ($LASTEXITCODE -ne 0) { throw "cargo build --release failed with exit code $LASTEXITCODE" }
}

$exeCandidates = @()
if ($Target) {
    $exeCandidates += (Join-Path $RepoRoot "target\$Target\release\simpleDouyin.exe")
}
$exeCandidates += (Join-Path $RepoRoot "target\release\simpleDouyin.exe")
$exePath = $exeCandidates | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $exePath) {
    throw "Built executable not found. Checked: $($exeCandidates -join ', ')"
}

$mpvDir = if ($env:MPV_DEV_DIR) { $env:MPV_DEV_DIR } else { Join-Path $RepoRoot "mpv-dev" }
$mpvDll = Join-Path $mpvDir "libmpv-2.dll"
if (-not (Test-Path $mpvDll)) {
    throw "libmpv-2.dll not found at $mpvDll (set MPV_DEV_DIR or place in ./mpv-dev)"
}

$angleBase = if ($env:ANGLE_DEV_DIR) { $env:ANGLE_DEV_DIR } else { Join-Path $RepoRoot "angle-dev" }
$angleCandidates = @(
    $angleBase,
    (Join-Path $angleBase "angle-x64\bin")
)
$angleDir = $angleCandidates | Where-Object {
    (Test-Path (Join-Path $_ "libEGL.dll")) -and (Test-Path (Join-Path $_ "libGLESv2.dll"))
} | Select-Object -First 1
if (-not $angleDir) {
    throw "ANGLE DLLs not found under $angleBase (set ANGLE_DEV_DIR or place in ./angle-dev)"
}

$distDir = Join-Path $RepoRoot "dist"
$distName = "simpleDouyin-$Tag-windows-x86_64"
$stageDir = Join-Path $distDir $distName
if (Test-Path $stageDir) {
    Remove-Item -Path $stageDir -Recurse -Force
}
New-Item -ItemType Directory -Force -Path $stageDir | Out-Null

Copy-Item $exePath (Join-Path $stageDir "simpleDouyin.exe") -Force
Copy-Item $mpvDll (Join-Path $stageDir "libmpv-2.dll") -Force
foreach ($angleDll in @("libEGL.dll", "libGLESv2.dll", "d3dcompiler_47.dll")) {
    $src = Join-Path $angleDir $angleDll
    if (-not (Test-Path $src)) {
        throw "$angleDll not found at $src"
    }
    Copy-Item $src (Join-Path $stageDir $angleDll) -Force
}
Copy-Item (Join-Path $RepoRoot "README.md") (Join-Path $stageDir "README.md") -Force
Copy-Item (Join-Path $RepoRoot "LICENSE") (Join-Path $stageDir "LICENSE") -Force

# 1. Portable ZIP package
$zipPath = Join-Path $distDir "$distName.zip"
if (Test-Path $zipPath) { Remove-Item $zipPath -Force }
$sevenZip = Find-Tool "7z.exe" @(
    "C:\Program Files\7-Zip\7z.exe",
    "C:\Program Files (x86)\7-Zip\7z.exe"
)
if ($sevenZip) {
    & $sevenZip a -tzip -mx=7 $zipPath "$stageDir\*" | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "7z failed with exit code $LASTEXITCODE" }
} else {
    Compress-Archive -Path "$stageDir\*" -DestinationPath $zipPath -CompressionLevel Optimal -Force
}
$zipShaPath = Write-Sha256File $zipPath

$artifacts = @($zipPath, $zipShaPath)

# 2. Inno Setup single-file EXE installer
if (-not $SkipInstaller) {
    $iscc = Find-Tool "ISCC.exe" @(
        "C:\Program Files (x86)\Inno Setup 6\ISCC.exe",
        "C:\Program Files\Inno Setup 6\ISCC.exe",
        (Join-Path $env:LOCALAPPDATA "Programs\Inno Setup 6\ISCC.exe")
    )
    if (-not $iscc) {
        throw "Inno Setup 6 (ISCC.exe) not found. Install it with: winget install JRSoftware.InnoSetup"
    }

    $issPath = Join-Path $RepoRoot "installer\simpleDouyin.iss"
    $setupBaseName = "$distName-setup"
    $setupExePath = Join-Path $distDir "$setupBaseName.exe"
    if (Test-Path $setupExePath) { Remove-Item $setupExePath -Force }

    Write-Host "Building Inno Setup installer with $iscc..."
    & $iscc `
        "/DMyAppVersion=$appVersion" `
        "/DMyAppFileVersion=$fileVersion" `
        "/DStageDir=$stageDir" `
        "/DOutputDirPath=$distDir" `
        "/DOutputBaseName=$setupBaseName" `
        $issPath
    if ($LASTEXITCODE -ne 0) { throw "ISCC.exe failed with exit code $LASTEXITCODE" }
    if (-not (Test-Path $setupExePath)) { throw "Expected installer not found at $setupExePath" }

    $setupShaPath = Write-Sha256File $setupExePath
    $artifacts += @($setupExePath, $setupShaPath)
}

if ($env:GITHUB_ENV) {
    Write-Output "zip_path=$zipPath" | Out-File -FilePath $env:GITHUB_ENV -Append -Encoding utf8
    Write-Output "zip_sha_path=$zipShaPath" | Out-File -FilePath $env:GITHUB_ENV -Append -Encoding utf8
    if (-not $SkipInstaller) {
        Write-Output "setup_path=$setupExePath" | Out-File -FilePath $env:GITHUB_ENV -Append -Encoding utf8
        Write-Output "setup_sha_path=$setupShaPath" | Out-File -FilePath $env:GITHUB_ENV -Append -Encoding utf8
    }
}

Write-Host "Generated artifacts:"
Get-Item $artifacts | Select-Object Name, Length | Format-Table -AutoSize
