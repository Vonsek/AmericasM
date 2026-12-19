$ErrorActionPreference = 'Stop'
$scriptPath = Join-Path $PSScriptRoot 'import-fivem.ps1'
$fixture = Join-Path $PSScriptRoot ('.picker-test-' + [Guid]::NewGuid().ToString('N'))
try {
    $source = Join-Path $fixture 'FiveM server'
    $trusted = Join-Path $fixture 'AmericasM install'
    $dest = Join-Path $fixture 'New server'
    New-Item -ItemType Directory -Path $source, (Join-Path $trusted 'resources') -Force | Out-Null
    foreach ($name in @('americasm-cli.exe', 'americasm-server.exe')) {
        New-Item -ItemType File -Path (Join-Path $trusted $name) | Out-Null
    }
    $target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $PSScriptRoot '..\target' }
    $builtCli = Join-Path $target 'debug\americasm-cli.exe'
    if (-not (Test-Path -LiteralPath $builtCli)) { throw 'Run cargo build -p americasm-cli before the picker tests.' }
    Copy-Item -LiteralPath $builtCli -Destination (Join-Path $trusted 'americasm-cli.exe') -Force
    # Both Windows archives need a double-click entry point beside the CLI.
    foreach ($workflow in @('ci-release', 'experimental')) {
        $path = Join-Path $PSScriptRoot "..\.github\workflows\$workflow.yml"
        $contents = Get-Content -LiteralPath $path -Raw
        $zip = $contents.IndexOf('Compress-Archive -Path "$dist\*"')
        foreach ($command in @(
            'Copy-Item "tools\import-fivem.ps1" "$dist\tools\import-fivem.ps1"',
            'Copy-Item "tools\Import FiveM Server.cmd" "$dist\Import FiveM Server.cmd"'
        )) {
            $copy = $contents.IndexOf($command)
            if ($copy -lt 0 -or $copy -gt $zip) { throw "$workflow archive missing $command" }
        }
    }
    # Exercise the actual entry point with a harmless picker in a path containing spaces.
    $entry = Join-Path $trusted 'Import FiveM Server.cmd'
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'Import FiveM Server.cmd') -Destination $entry
    $tools = New-Item -ItemType Directory -Path (Join-Path $trusted 'tools')
    Set-Content -LiteralPath (Join-Path $tools.FullName 'import-fivem.ps1') -Value 'Write-Output "picker reached"' -Encoding Ascii
    $result = & $entry
    if ($LASTEXITCODE -ne 0 -or $result -notcontains 'picker reached') { throw 'Launcher did not reach the bundled picker' }
    # Windows PowerShell -File binds defaults before PSScriptRoot is set.
    $bundled = Join-Path $tools.FullName 'import-fivem.ps1'
    Copy-Item -LiteralPath $scriptPath -Destination $bundled -Force
    $bundledPlan = & "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -STA -OutputFormat XML -File $bundled -Source $source -NonInteractive -DryRun
    if ($LASTEXITCODE -ne 0 -or $bundledPlan.Executable -ne (Join-Path $trusted 'americasm-cli.exe')) {
        throw 'Bundled picker did not resolve its own installation root'
    }
    $dump = Join-Path $source 'explicit dump.sql'
    New-Item -ItemType File -Path $dump | Out-Null
    $plan = & $scriptPath -Source $source -Output $dest -AmericasMRoot $trusted -Sql $dump -NonInteractive -DryRun
    $expected = @('import-server', $source, '--output', $dest, '--adapters', (Join-Path $trusted 'resources'), '--sql', $dump, '--start', (Join-Path $trusted 'americasm-server.exe'))
    if (($plan.Arguments | ConvertTo-Json -Compress) -ne ($expected | ConvertTo-Json -Compress)) { throw 'Incorrect argument array' }
    if ($plan.Executable -ne (Join-Path $trusted 'americasm-cli.exe')) { throw 'Wrong CLI' }
    if ($plan.Report -ne (Join-Path $dest 'compat-report.json')) { throw 'Wrong report path' }
    if (Test-Path -LiteralPath $dest) { throw 'Dry run created destination' }
    $custom = & $scriptPath -Source $source -AmericasMRoot $trusted -NonInteractive -ScriptCharacters -DryRun
    if ($custom.Arguments -notcontains '--script-characters') { throw 'Missing creator choice' }
    $defaultPlan = & $scriptPath -Source $source -AmericasMRoot $trusted -NonInteractive -DryRun
    if ($defaultPlan.Arguments -contains '--sql') { throw 'SQL must be explicitly selected' }
    if ($defaultPlan.Arguments[3] -ne (Join-Path $fixture 'FiveM server-americasm')) { throw 'Expected a new sibling destination' }
    $cfg = Join-Path $source 'server.cfg'
    Set-Content -LiteralPath $cfg -Value '# set mysql_connection_string "ignored"'
    $noDatabase = & $scriptPath -Source $source -AmericasMRoot $trusted -NonInteractive -DryRun
    if ($noDatabase.NeedsSqlExport -ne $false) { throw 'Comment was mistaken for a database directive' }
    Set-Content -LiteralPath $cfg -Value 'set mysql_connection_string "private-placeholder"'
    $needsDatabase = & $scriptPath -Source $source -AmericasMRoot $trusted -NonInteractive -DryRun
    if ($needsDatabase.NeedsSqlExport -ne $true) { throw 'MySQL source needs a dump prompt before starting' }
    if (($needsDatabase | ConvertTo-Json) -match 'private-placeholder') { throw 'Database settings leaked' }
    Set-Content -LiteralPath $cfg -Value 'exec "db settings.cfg"'
    Set-Content -LiteralPath (Join-Path $source 'db settings.cfg') -Value 'set mysql_connection_string "private-placeholder"'
    $included = & $scriptPath -Source $source -AmericasMRoot $trusted -NonInteractive -DryRun
    if ($included.NeedsSqlExport -ne $true) { throw 'Included MySQL connection did not request an export' }
    if (($included | ConvertTo-Json) -match 'private-placeholder') { throw 'Included connection leaked' }
    $withDatabase = & $scriptPath -Source $source -AmericasMRoot $trusted -Sql $dump -NonInteractive -DryRun
    if ($withDatabase.NeedsSqlExport -ne $false) { throw 'Already supplied an export' }
    New-Item -ItemType Directory -Path $dest | Out-Null
    function Assert-Rejected([scriptblock]$action, [string]$message) {
        try { & $action; throw 'Unexpected success' }
        catch { if ($_.Exception.Message -notlike "*$message*") { throw } }
    }
    Assert-Rejected { & $scriptPath -Source $source -Output $dest -AmericasMRoot $trusted -NonInteractive -DryRun } 'already exists'
    Assert-Rejected { & $scriptPath -Source $source -Output (Join-Path $source 'nested') -AmericasMRoot $trusted -NonInteractive -DryRun } 'outside the source'
    Assert-Rejected { & $scriptPath -Source $source -AmericasMRoot $source -NonInteractive -DryRun } 'outside the source'
    Assert-Rejected { & $scriptPath -Source $source -AmericasMRoot $trusted -NonInteractive } 'TrustScripts'
    Write-Output 'Picker argument and validation tests passed.'
} finally {
    if (Test-Path -LiteralPath $fixture) {
        $resolvedFixture = (Resolve-Path -LiteralPath $fixture).Path
        if (-not $resolvedFixture.StartsWith($PSScriptRoot + '\.picker-test-', [StringComparison]::OrdinalIgnoreCase)) { throw 'Unexpected fixture path' }
        Remove-Item -LiteralPath $resolvedFixture -Recurse -Force
    }
}
