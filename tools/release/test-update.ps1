# Run from the repository root after building NSIS and both Windows CLIs.
$ErrorActionPreference = "Stop"
$config = Get-Content -LiteralPath "src-tauri/tauri.conf.json" -Raw -Encoding UTF8 | ConvertFrom-Json
$version = $config.version
$bundle = "target/release/bundle/nsis/$($config.productName)_$($version)_x64-setup.exe"
$name = "Moss_$($version)_x64-setup.exe"
$work = [IO.Directory]::CreateTempSubdirectory("moss-update-")
$fixture = Join-Path $work.FullName "release"
$key = Join-Path $work.FullName "test.key"
try {
    New-Item -ItemType Directory -Path $fixture | Out-Null
    $installer = Join-Path $fixture $name
    Copy-Item -LiteralPath $bundle -Destination $installer
    Copy-Item -LiteralPath "target/release/launcher-cli.exe","target/release/mossbridge-server.exe" -Destination $fixture
    # Keep signing and test material out of all artifact directories and logs.
    if ($env:TAURI_SIGNING_PRIVATE_KEY -or $env:TAURI_SIGNING_PRIVATE_KEY_PATH -or $env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD) {
        throw "Run the rehearsal without a release key in the environment."
    }
    pnpm tauri signer generate --ci -w $key *> $null
    if ($LASTEXITCODE -ne 0) { throw "Cannot generate temporary updater key" }
    pnpm tauri signer sign -f $key --app-version $version $installer *> $null
    if ($LASTEXITCODE -ne 0) { throw "Cannot sign test installer" }
    Remove-Item -LiteralPath $key
    ./tools/release/write-manifest.ps1 -ArtifactDirectory $fixture -Version $version -Tag "v$version" -Repository "baicaibucai1/Moss-Launcher"
    $expected = @($name, "$name.sig", "latest.json", "launcher-cli.exe", "mossbridge-server.exe") | Sort-Object
    $lines = @(Get-Content -LiteralPath (Join-Path $fixture "SHA256SUMS.txt"))
    if ($lines.Count -ne $expected.Count) { throw "Wrong SHA256SUMS entry count" }
    for ($i = 0; $i -lt $expected.Count; $i++) {
        $hash = (Get-FileHash -LiteralPath (Join-Path $fixture $expected[$i]) -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($lines[$i] -cne "$hash  $($expected[$i])") { throw "Manifest mismatch for $($expected[$i])" }
    }
    $env:MOSS_UPDATE_FIXTURE = $fixture
    cargo test --locked --offline -p mossbridge-app --test release_update -- --ignored --exact signed_update_roundtrip
    if ($LASTEXITCODE -ne 0) { throw "Updater rehearsal failed" }
    # Ensure the release allowlist prevents unrelated files from being published.
    New-Item -ItemType File -Path (Join-Path $fixture "unexpected.txt") | Out-Null
    try {
        ./tools/release/write-manifest.ps1 -ArtifactDirectory $fixture -Version $version -Tag "v$version" -Repository "baicaibucai1/Moss-Launcher"
        throw "Release validation accepted an unexpected file"
    } catch {
        if ($_.Exception.Message -notlike "Unexpected artifacts in release directory:*") { throw }
        Write-Output "Verified rejection of unexpected files"
    }
} finally {
    Remove-Item Env:MOSS_UPDATE_FIXTURE -ErrorAction SilentlyContinue
    if ($work.Parent.FullName -eq [IO.Path]::TrimEndingDirectorySeparator([IO.Path]::GetTempPath()) -and $work.Name.StartsWith("moss-update-")) {
        Remove-Item -LiteralPath $work.FullName -Recurse -Force
    }
}
