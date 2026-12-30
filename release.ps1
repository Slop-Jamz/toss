# Builds and tests a release into dist\release. With -Publish it also puts the source and the exe
# on GitHub, where the Slop Jamz dashboard offers it.
#   powershell -ExecutionPolicy Bypass -File release.ps1 -Version 0.1.0 -NotesFile notes.txt [-Publish]
param(
    [Parameter(Mandatory)][ValidatePattern('^\d+\.\d+\.\d+$')][string]$Version,
    [Parameter(Mandatory)][string]$NotesFile,
    [switch]$Publish
)
$ErrorActionPreference = 'Stop'
$NotesFile = (Resolve-Path -LiteralPath $NotesFile).Path
Set-Location -LiteralPath $PSScriptRoot
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:ProgramFiles\GitHub CLI;$env:PATH"
if (git status --porcelain) { throw 'Commit the changes first, so the release matches the source.' }
if (-not (Select-String -LiteralPath Cargo.toml -SimpleMatch "version = `"$Version`"" -Quiet)) { throw "Set the version in Cargo.toml to $Version first." }

& "$PSScriptRoot\build.ps1"
if (git status --porcelain) { throw 'The build changed Cargo.lock. Commit it first.' }
& "$PSScriptRoot\publish-source.ps1" -Message "Source of version $Version" -Publish:$Publish
if ($Publish) {
    gh release create "v$Version" "$PSScriptRoot\dist\release\Toss.exe" --repo Slop-Jamz/toss --title "Toss $Version" --notes-file $NotesFile --latest
    if ($LASTEXITCODE -ne 0) { throw 'Publishing failed' }
}
