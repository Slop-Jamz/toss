# Publishes the committed source to the public repo as one commit, without the local
# history. Without -Publish it only checks and lists what would go up.
#   powershell -ExecutionPolicy Bypass -File publish-source.ps1 [-Message "..."] [-Publish]
# Files marked export-ignore in .gitattributes stay private.
param([string]$Message = 'Update source', [switch]$Publish)
$ErrorActionPreference = 'Stop'
Set-Location -LiteralPath $PSScriptRoot
$repo = 'Slop-Jamz/toss'
$env:PATH = "$env:ProgramFiles\GitHub CLI;$env:PATH"
function Assert-Ok($what) { if ($LASTEXITCODE -ne 0) { throw "$what failed" } }
if (git status --porcelain) { throw 'Commit the changes first: only committed files are published.' }

$tmp = Join-Path ([IO.Path]::GetTempPath()) ('source-' + [guid]::NewGuid())
$tree = "$tmp\tree"
New-Item -ItemType Directory $tree | Out-Null
try {
    git -c core.autocrlf=false archive -o "$tmp\source.tar" HEAD; Assert-Ok 'Export'
    & "$env:WINDIR\System32\tar.exe" -xf "$tmp\source.tar" -C $tree; Assert-Ok 'Unpacking'

    # Nothing private may go up: it can't be taken back.
    $private = @($env:USERNAME, ($env:USERNAME.ToCharArray() -join "`0")) # plain and UTF-16
    Get-ChildItem "$env:USERPROFILE\*signing key*\*key*" -File -ErrorAction SilentlyContinue | ForEach-Object { $private += [IO.File]::ReadAllText($_.FullName).Trim() }
    $latin = [Text.Encoding]::GetEncoding('iso-8859-1')
    $files = Get-ChildItem -LiteralPath $tree -Recurse -File -Force
    foreach ($f in $files) {
        $name = $f.FullName.Substring($tree.Length + 1)
        $text = $name + "`n" + $latin.GetString([IO.File]::ReadAllBytes($f.FullName))
        foreach ($p in $private) {
            if ($p -and $text.IndexOf($p, [StringComparison]::OrdinalIgnoreCase) -ge 0) { throw "$name contains this PC's user name or a signing key. Nothing was published." }
        }
        '{0,9:n0}  {1}' -f $f.Length, $name
    }
    "$($files.Count) files checked, nothing private found."

    if ($Publish) {
        git -c core.autocrlf=false clone --quiet "https://github.com/$repo.git" "$tmp\public"; Assert-Ok 'Download of the public repo'
        Get-ChildItem -LiteralPath "$tmp\public" -Force | Where-Object Name -ne '.git' | Remove-Item -Recurse -Force
        Get-ChildItem -LiteralPath $tree -Force | Copy-Item -Destination "$tmp\public" -Recurse -Force
        Set-Location -LiteralPath "$tmp\public"
        git config core.autocrlf false
        git config user.name 'Krunkburrito'
        git config user.email '53886588+Krunkburrito@users.noreply.github.com'
        git add -A; Assert-Ok 'Adding files'
        if (git status --porcelain) {
            git commit --quiet -m $Message; Assert-Ok 'Commit'
            git push --quiet origin HEAD; Assert-Ok 'Upload'
            "Source published to https://github.com/$repo"
        } else { 'The public source is already up to date.' }
    }
} finally {
    Set-Location -LiteralPath $PSScriptRoot
    Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
}
