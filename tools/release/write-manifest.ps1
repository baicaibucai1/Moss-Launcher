param(
    [Parameter(Mandatory)][string]$ArtifactDirectory,
    [Parameter(Mandatory)][string]$Version,
    [Parameter(Mandatory)][string]$Tag,
    [Parameter(Mandatory)][string]$Repository
)
$ErrorActionPreference = "Stop"
$installerName = "Moss_${version}_x64-setup.exe"
$installer = Join-Path $artifactDirectory $installerName
$signature = "$installer.sig"
$latestPath = Join-Path $artifactDirectory "latest.json"

if ($tag -ne "v$version") {
  throw "Release tag $tag does not match version v$version"
}
$configVersion = (Get-Content "src-tauri/tauri.conf.json" -Raw -Encoding UTF8 | ConvertFrom-Json).version
$packageVersion = (Get-Content "package.json" -Raw | ConvertFrom-Json).version
if ($configVersion -ne $version -or $packageVersion -ne $version) {
  throw "Release version mismatch: tauri.conf.json=$configVersion package.json=$packageVersion expected=$version"
}
if (-not (Test-Path -LiteralPath $installer -PathType Leaf)) {
  throw "Installer is missing: $installer"
}
if (-not (Test-Path -LiteralPath $signature -PathType Leaf)) {
  throw "Updater signature is missing: $signature"
}

$signatureText = (Get-Content -LiteralPath $signature -Raw).Trim()
if ([string]::IsNullOrWhiteSpace($signatureText)) {
  throw "Updater signature file is empty: $signature"
}
$downloadUrl = "https://github.com/$Repository/releases/download/$tag/$installerName"
$latest = [ordered]@{
  version = $version
  notes = "Moss 启动器 $version"
  pub_date = (Get-Date).ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ssZ")
  platforms = [ordered]@{
    "windows-x86_64" = [ordered]@{
      signature = $signatureText
      url = $downloadUrl
    }
  }
}
$latestJson = ($latest | ConvertTo-Json -Depth 8).Replace("`r`n", "`n")
[IO.File]::WriteAllText($latestPath, $latestJson + "`n", [Text.UTF8Encoding]::new($false))

$writtenLatest = Get-Content -LiteralPath $latestPath -Raw | ConvertFrom-Json
$platform = $writtenLatest.platforms.PSObject.Properties["windows-x86_64"]
if ($null -eq $platform) {
  throw "latest.json is missing platforms.windows-x86_64"
}
if ([string]$writtenLatest.version -ne $version) {
  throw "latest.json version $($writtenLatest.version) does not equal $version"
}
if ([string]$platform.Value.url -ne $downloadUrl) {
  throw "latest.json windows-x86_64 URL $($platform.Value.url) does not equal $downloadUrl"
}
if ([string]$platform.Value.signature -ne $signatureText) {
  throw "latest.json signature does not equal the contents of $installerName.sig"
}

$requiredNames = @(
  $installerName,
  "$installerName.sig",
  "latest.json",
  "launcher-cli.exe",
  "mossbridge-server.exe"
)
foreach ($name in $requiredNames) {
  if (-not (Test-Path -LiteralPath (Join-Path $artifactDirectory $name) -PathType Leaf)) {
    throw "Required release artifact is missing: $name"
  }
}

$manifestPath = Join-Path $artifactDirectory "SHA256SUMS.txt"
Remove-Item -LiteralPath $manifestPath -Force -ErrorAction SilentlyContinue
$presentNames = @(
  Get-ChildItem -LiteralPath $artifactDirectory -File |
    Where-Object Name -ne "SHA256SUMS.txt" |
    Select-Object -ExpandProperty Name
)
$missingNames = @($requiredNames | Where-Object { $_ -notin $presentNames })
$unexpectedNames = @($presentNames | Where-Object { $_ -notin $requiredNames })
if ($missingNames.Count -gt 0) {
  throw "SHA256SUMS input artifacts missing: $($missingNames -join ', ')"
}
if ($unexpectedNames.Count -gt 0) {
  throw "Unexpected artifacts in release directory: $($unexpectedNames -join ', ')"
}

$manifestLines = foreach ($name in ($requiredNames | Sort-Object)) {
  $hash = (Get-FileHash -LiteralPath (Join-Path $artifactDirectory $name) -Algorithm SHA256).Hash.ToLowerInvariant()
  "$hash  $name"
}
[IO.File]::WriteAllText(
  $manifestPath,
  ($manifestLines -join "`n") + "`n",
  [Text.ASCIIEncoding]::new()
)
Write-Output "Verified release files for $tag"
