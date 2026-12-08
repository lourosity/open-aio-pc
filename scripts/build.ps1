$ErrorActionPreference = "Stop"

$cargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
if (Test-Path $cargoBin) {
    $env:Path = "$cargoBin;" + $env:Path
}

$hostTriple = (& rustc -vV | Select-String -Pattern "^host:\s*(.+)$").Matches[0].Groups[1].Value.Trim()
if ($hostTriple -like "*-windows-gnu") {
    $dlltool = Get-Command dlltool.exe -ErrorAction SilentlyContinue
    if (-not $dlltool) {
        $winlibsRoot = Join-Path $env:LOCALAPPDATA "Microsoft\WinGet\Packages"
        $found = Get-ChildItem $winlibsRoot -Recurse -Filter "dlltool.exe" -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($found) {
            $env:Path = "$($found.DirectoryName);" + $env:Path
        } else {
            Write-Error @"
MinGW dlltool.exe was not found for the $hostTriple Rust toolchain.
Install WinLibs (no admin needed) with:
  winget install --id BrechtSanders.WinLibs.POSIX.MSVCRT -e --scope user --accept-source-agreements --accept-package-agreements
Or switch to MSVC Build Tools if installed.
"@
            exit 1
        }
    }
}

$repoRoot = Split-Path -Parent $PSScriptRoot
Push-Location $repoRoot
try {
    & cargo build --release --workspace @args
    if ($LASTEXITCODE -ne 0) {
        exit $LASTEXITCODE
    }
} finally {
    Pop-Location
}
