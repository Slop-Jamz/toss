# Builds dist\release\Toss.exe, the file to give to friends, and runs the self-test on it.
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot
# Keep this PC's folder names (and so the user name) out of the exe.
$cargo = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { "$env:USERPROFILE\.cargo" }
$flags = '-C', 'target-feature=+crt-static', "--remap-path-prefix=$cargo=cargo", "--remap-path-prefix=$PSScriptRoot=toss", "--remap-path-prefix=$env:USERPROFILE=home"
$env:CARGO_ENCODED_RUSTFLAGS = $flags -join [char]0x1f
$ErrorActionPreference = 'Continue'
cargo build --release --target-dir target\share
if ($LASTEXITCODE) { throw 'Build failed' }
$exe = 'target\share\release\toss.exe'
# Only as part of a path: the bare name can also be part of an ordinary word.
$text = [Text.Encoding]::GetEncoding(28591).GetString([IO.File]::ReadAllBytes("$PSScriptRoot\$exe")).Replace("`0", '')
if ($text -match "[\\/]$([regex]::Escape($env:USERNAME))[\\/]") { throw "The exe contains this PC's user name" }
& ".\$exe" --selftest | Tee-Object -Variable report
if ($report -notcontains 'ALL PASSED') { throw 'Self-test failed' }
New-Item -ItemType Directory -Force dist\release | Out-Null
Copy-Item $exe 'dist\release\Toss.exe' -Force
