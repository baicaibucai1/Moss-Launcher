# This job owns the entire disposable runner. Never exercise registration on a developer PC.
$ErrorActionPreference = "Stop"
if (-not $IsWindows -or $env:GITHUB_ACTIONS -ne "true" -or $env:MOSS_RUNNER_ENVIRONMENT -ne "github-hosted") {
    throw "Requires a disposable GitHub-hosted Windows runner"
}
$config = Get-Content -LiteralPath "src-tauri/tauri.conf.json" -Raw -Encoding UTF8 | ConvertFrom-Json
$product = $config.productName
$installer = (Resolve-Path -LiteralPath "target/release/bundle/nsis/$($product)_$($config.version)_x64-setup.exe").Path
$uninstallRoot = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall"
$registration = Join-Path $uninstallRoot $product
$data = Join-Path $env:APPDATA "Mossbridge"
foreach ($path in @($data, $registration, "$uninstallRoot\Mossbridge", "$env:LOCALAPPDATA\$product", "$env:LOCALAPPDATA\Mossbridge")) {
    if (Test-Path -LiteralPath $path) { throw "Existing installation or data in clean runner" }
}
$target = Join-Path $env:RUNNER_TEMP "Moss 安装验收"
if (Test-Path -LiteralPath $target) { throw "Test directory is not clean" }
$binary = Join-Path $target "mossbridge-app.exe"
$marker = Join-Path $data "install-test.txt"
$value = [guid]::NewGuid().ToString()
foreach ($step in @("first install", "reinstall")) {
    if (Get-Process -Name mossbridge-app -ErrorAction SilentlyContinue) { throw "Launcher is running" }
    # NSIS requires the unquoted /D argument to be last, even when it contains spaces.
    $process = Start-Process -FilePath $installer -ArgumentList "/S /D=$target" -Wait -PassThru -WindowStyle Hidden
    if ($process.ExitCode -ne 0) { throw "NSIS failed during $step ($($process.ExitCode))" }
    if (Get-Process -Name mossbridge-app -ErrorAction SilentlyContinue) { throw "Unexpected launcher start" }
    $entry = Get-ItemProperty -LiteralPath $registration
    if ($entry.InstallLocation.Trim('"') -ne $target -or $entry.DisplayVersion -ne $config.version -or
        $entry.MainBinaryName -ne "mossbridge-app.exe" -or !(Test-Path -LiteralPath "$target\uninstall.exe" -PathType Leaf)) {
        throw "Incorrect registration after $step"
    }
    node tools/release/verify-install.mjs $binary
    if ($LASTEXITCODE -ne 0) { throw "Installed executable validation failed" }
    if ($step -eq "first install") {
        New-Item -ItemType Directory -Path $data | Out-Null
        [IO.File]::WriteAllText($marker, $value)
    } elseif ([IO.File]::ReadAllText($marker) -cne $value) {
        throw "Reinstall modified user data"
    }
    Write-Output "Verified $step"
}
# The runner is discarded after the job, including all files and registry entries.
