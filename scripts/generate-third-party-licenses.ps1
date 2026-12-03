#!/usr/bin/env pwsh
# Regenerate LICENSE and NOTICE for every published crate.
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Push-Location $root
try {
    $crates = @(
        'shaul-core',
        'shaul-http',
        'shaul-hub',
        'shaul-bt',
        'shaul-ed2k',
        'shaul-ftp',
        'shaul-hls',
        'shaul-dash',
        'shaul',
        'shaul-cli'
    )
    foreach ($crate in $crates) {
        Write-Host "Generating third-party licenses for $crate"
        & cargo about generate `
            --manifest-path "crates/$crate/Cargo.toml" `
            --all-features `
            --locked `
            --fail `
            -c about.toml `
            -o "crates/$crate/NOTICE" `
            about.hbs
        if ($LASTEXITCODE -ne 0) {
            throw "cargo-about failed for $crate"
        }
        $notice = Join-Path $root "crates/$crate/NOTICE"
        $content = [IO.File]::ReadAllText($notice).Replace("`r`n", "`n").Replace("`r", "`n")
        $utf8 = New-Object System.Text.UTF8Encoding($false)
        [IO.File]::WriteAllText($notice, $content, $utf8)
        Copy-Item -Force (Join-Path $root 'LICENSE') (Join-Path $root "crates/$crate/LICENSE")
    }
}
finally {
    Pop-Location
}
