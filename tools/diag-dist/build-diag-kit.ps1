<#
.SYNOPSIS
  Builds, signs and (with -Publish) releases the developer diagnostics kit.

.DESCRIPTION
  Runs on the release PC (the release key never leaves it; there is no CI for this).
  1. Version X.Y.(Z+1)-diag.N from Cargo.toml (Cargo.toml/Cargo.lock are restored afterwards).
  2. cargo build --profile diag with the `diag` feature on the client and the server.
  3. Signs every file a developer installs with the release key and verifies it against the
     public key compiled into Setup.
  4. Zips dist\diag-kit\americasm-diag-kit-<version>.zip.
  5. -Publish: uploads it as a release in the private repo (gh, your own login).

.EXAMPLE
  powershell -ExecutionPolicy Bypass -File tools\diag-dist\build-diag-kit.ps1 -Publish
#>
param(
  [string]$Key = "$env:USERPROFILE\AmericasM-Release-Key\release.key",
  [int]$Build = 0,
  [string]$Repo = "Vonsek/AmericasM-Diag",
  [switch]$Publish
)
$ErrorActionPreference = "Stop"
$root = (Resolve-Path "$PSScriptRoot\..\..").Path
Set-Location $root
if (-not (Test-Path $Key)) { throw "Release key not found: $Key" }

# 1. Version.
$m = Select-String -Path Cargo.toml -Pattern '^version = "(\d+)\.(\d+)\.(\d+)"' | Select-Object -First 1
if (-not $m) { throw "No workspace version in Cargo.toml" }
$g = $m.Matches[0].Groups
$base = "$($g[1].Value).$($g[2].Value).$([int]$g[3].Value + 1)"
if ($Build -le 0) {
  # Next number for this release line (3.5.1-diag.1, .2, ...).
  $Build = 1
  $tags = gh release list --repo $Repo --limit 100 --json tagName --jq ".[].tagName" 2>$null
  foreach ($t in $tags) { if ($t -match ('^v' + [regex]::Escape($base) + '-diag\.(\d+)$')) { $Build = [math]::Max($Build, [int]$Matches[1] + 1) } }
}
$ver = "$base-diag.$Build"
Write-Host "== Diag kit $ver" -ForegroundColor Cyan
$sha = (git rev-parse --short HEAD).Trim()

$cargoBak = Get-Content Cargo.toml -Raw
$lockBak = Get-Content Cargo.lock -Raw
try {
  $lines = Get-Content Cargo.toml
  $lines[$m.LineNumber - 1] = "version = `"$ver`""
  Set-Content Cargo.toml $lines
  cargo update --workspace
  if ($LASTEXITCODE -ne 0) { throw "cargo update --workspace failed" }

  # 2. Build.
  $tgt = "x86_64-pc-windows-msvc"
  $pkgs = @("americasm-client-asi", "americasm-proxy", "americasm-installer", "americasm-server", "americasm-cli", "americasm-diag")
  $hasAmDiag = Test-Path "tools\am-diag\Cargo.toml"
  if ($hasAmDiag) { $pkgs += "am-diag" }
  $pargs = @(); foreach ($p in $pkgs) { $pargs += @("-p", $p) }
  cargo build --profile diag --target $tgt @pargs --features "americasm-client-asi/diag,americasm-server/diag"
  if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
  $hasDotnet = $null -ne (Get-Command dotnet -ErrorAction SilentlyContinue)
  if ($hasDotnet) {
    dotnet build dotnet/AmericasM.Runtime -c Release -o target/dotnet
    if ($LASTEXITCODE -ne 0) { throw "dotnet build failed" }
  }
  cargo build --release -p americasm-proto --bin americasm-sign
  if ($LASTEXITCODE -ne 0) { throw "building americasm-sign failed" }
} finally {
  Set-Content Cargo.toml $cargoBak -NoNewline
  Set-Content Cargo.lock $lockBak -NoNewline
}

# 3. Stage.
$t = "target\$tgt\diag"
$sign = "target\release\americasm-sign.exe"
$out = "dist\diag-kit"
$kit = "$out\americasm-diag-kit-$ver"
if (Test-Path $kit) { Remove-Item -Recurse -Force $kit }
New-Item -ItemType Directory -Force -Path $kit, "$kit\tools", "$kit\symbols", "$kit\docs" | Out-Null
Copy-Item "$t\americasm.dll" "$kit\americasm.asi"
Copy-Item "$t\americasm_proxy.dll" "$kit\americasm_proxy.dll"
Copy-Item "$t\AmericasM-Setup.exe" "$kit\AmericasM-Setup.exe"
Copy-Item "americasm-signatures.toml" "$kit\americasm-signatures.toml"
Copy-Item "server.example.toml" "$kit\server.example.toml"
Copy-Item -Recurse "resources" "$kit\resources"
if ($hasDotnet) { New-Item -ItemType Directory -Force "$kit\dotnet" | Out-Null; Copy-Item "target\dotnet\AmericasM.Runtime.*" "$kit\dotnet\" }
$tools = @("americasm-server.exe", "americasm-cli.exe", "americasm-diag.exe")
if ($hasAmDiag) { $tools += "am-diag.exe" }
foreach ($f in $tools) { Copy-Item "$t\$f" "$kit\tools\$f" }
Get-ChildItem "$t\*.pdb" -ErrorAction SilentlyContinue | Copy-Item -Destination "$kit\symbols\"
foreach ($d in "DIAGNOSTICS.md", "DIAGNOSTICS_AGENTS.md", "DIAG_SCHEMA.md", "DIAG_CODE_INTEGRATION.md") {
  if (Test-Path "docs\$d") { Copy-Item "docs\$d" "$kit\docs\$d" }
}
Copy-Item "tools\diag-dist\KIT_README.txt" "$kit\README.txt"
if ($hasAmDiag) {
  Copy-Item "tools\am-diag\README.md" "$kit\docs\AM_DIAG.md" -ErrorAction SilentlyContinue
  Copy-Item "tools\am-diag\AGENTS.md" "$kit\docs\AM_DIAG_AGENTS.md" -ErrorAction SilentlyContinue
}

# 4. Sign and verify.
$pubkey = (Select-String -Path apps\americasm-installer\src\locator.rs -Pattern 'None => "([0-9a-f]{64})"').Matches[0].Groups[1].Value
if (-not $pubkey) { throw "release public key not found in locator.rs" }
$signed = @("americasm.asi", "americasm_proxy.dll", "americasm-signatures.toml", "AmericasM-Setup.exe") + ($tools | ForEach-Object { "tools\$_" })
foreach ($f in $signed) {
  & $sign sign "$kit\$f" --key $Key --version $ver
  if ($LASTEXITCODE -ne 0) { throw "signing $f failed" }
  & $sign verify "$kit\$f" --sig "$kit\$f.sig.json" --pubkey $pubkey --version $ver
  if ($LASTEXITCODE -ne 0) { throw "$f does not verify against the release key" }
}
$builtAt = (Get-Date).ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ssZ")
# Record schema the recorder in this kit writes (crates/americasm-diagschema).
$schema = ""; $schemaVer = 0
$sm = Select-String -Path crates\americasm-diagschema\src\lib.rs -Pattern '^pub const RECORD_SCHEMA: &str = "([^"]+)"' -ErrorAction SilentlyContinue
if ($sm) { $schema = $sm.Matches[0].Groups[1].Value }
$sv = Select-String -Path crates\americasm-diagschema\src\lib.rs -Pattern '^pub const RECORD_SCHEMA_VERSION: u32 = (\d+)' -ErrorAction SilentlyContinue
if ($sv) { $schemaVer = [int]$sv.Matches[0].Groups[1].Value }
if (-not $schema) { throw "record schema not found in crates\americasm-diagschema\src\lib.rs" }
$toolsJson = ($tools | ForEach-Object { "`"$_`"" }) -join ","
Set-Content "$kit\diag-build.json" "{`"version`":`"$ver`",`"commit`":`"$sha`",`"built_at`":`"$builtAt`",`"record_schema`":`"$schema`",`"record_schema_version`":$schemaVer,`"features`":[`"diag`"],`"tools`":[$toolsJson]}"
$zip = "$out\americasm-diag-kit-$ver.zip"
if (Test-Path $zip) { Remove-Item $zip }
Compress-Archive -Path "$kit\*" -DestinationPath $zip
Write-Host "== Kit: $zip" -ForegroundColor Green

# 5. Publish to the private repo.
if ($Publish) {
  $notes = "Developer diagnostics build $ver (commit $sha, record schema $schema). Private: do not share outside the invited developers.`n`nInstall: unzip, then ``AmericasM-Setup.exe diag install --target <game folder> --kit <unzipped folder>``. Update later with ``diag update``. See docs\DIAGNOSTICS.md in the kit."
  gh release create "v$ver" $zip --repo $Repo --title "AmericasM diag $ver" --notes $notes
  if ($LASTEXITCODE -ne 0) { throw "gh release create failed" }
  Write-Host "== Published v$ver to $Repo" -ForegroundColor Green
}
