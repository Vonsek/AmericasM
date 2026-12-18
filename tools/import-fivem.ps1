<#
.SYNOPSIS
  Select a local FiveM server folder and import it into a new AmericasM server.
.DESCRIPTION
  Run from the trusted AmericasM installation's tools folder with Windows PowerShell.
  The installation root must contain americasm-cli.exe, americasm-server.exe and resources.
  Supply -AmericasMRoot to use another trusted installation. By default the destination
  is a new sibling of the source folder. The source server binaries are never run.
.EXAMPLE
  powershell -File tools\import-fivem.ps1
.EXAMPLE
  .\tools\import-fivem.ps1 -Source 'D:\FiveM Server' -AmericasMRoot 'D:\AmericasM' -NonInteractive -DryRun
#>
[CmdletBinding()]
param(
    [string]$Source,
    [string]$Output,
    [string]$AmericasMRoot,
    [string]$Sql,
    [switch]$ScriptCharacters,
    [switch]$NonInteractive,
    [switch]$TrustScripts,
    [switch]$DryRun
)

$ErrorActionPreference = 'Stop'
if (-not $PSBoundParameters.ContainsKey('AmericasMRoot')) {
    $AmericasMRoot = Split-Path -Parent $PSScriptRoot
}

function Get-AbsolutePath([string]$Path) {
    return $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Path)
}

function Test-Within([string]$Path, [string]$Parent) {
    $parentPath = $Parent.TrimEnd('\')
    $candidate = $Path.TrimEnd('\')
    return $candidate.Equals($parentPath, [StringComparison]::OrdinalIgnoreCase) -or
        $candidate.StartsWith($parentPath + '\', [StringComparison]::OrdinalIgnoreCase)
}

if (-not $NonInteractive) {
    Add-Type -AssemblyName System.Windows.Forms
    if (-not $Source) {
        $picker = New-Object System.Windows.Forms.FolderBrowserDialog
        try {
            $picker.Description = 'Select your existing FiveM server folder.'
            $picker.ShowNewFolderButton = $false
            if ($picker.ShowDialog() -ne [System.Windows.Forms.DialogResult]::OK) { return }
            $Source = $picker.SelectedPath
        } finally { $picker.Dispose() }
    }
}

if (-not $Source) { throw 'Supply -Source for noninteractive use.' }
$Source = Get-AbsolutePath $Source
if (-not (Test-Path -LiteralPath $Source -PathType Container)) { throw 'Source folder does not exist.' }
$AmericasMRoot = Get-AbsolutePath $AmericasMRoot
if (Test-Within $AmericasMRoot $Source) { throw 'The trusted AmericasM installation must be outside the source folder.' }
$cli = Join-Path $AmericasMRoot 'americasm-cli.exe'
$server = Join-Path $AmericasMRoot 'americasm-server.exe'
$adapters = Join-Path $AmericasMRoot 'resources'
foreach ($path in @($cli, $server)) {
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) { throw "Missing trusted AmericasM executable: $path" }
}
if (-not (Test-Path -LiteralPath $adapters -PathType Container)) { throw 'Missing trusted AmericasM resources folder.' }

if (-not $Output) {
    $sourceDirectory = Get-Item -LiteralPath $Source
    if (-not $sourceDirectory.Parent) { throw 'Supply -Output when importing a drive root.' }
    $base = Join-Path $sourceDirectory.Parent.FullName ($sourceDirectory.Name + '-americasm')
    $Output = $base
    $suffix = 2
    while (Test-Path -LiteralPath $Output) {
        $Output = "$base-$suffix"
        $suffix++
    }
}
$Output = Get-AbsolutePath $Output
if (Test-Within $Output $Source) { throw 'The destination must be outside the source folder.' }
if (Test-Path -LiteralPath $Output) { throw 'The destination already exists. Choose a new folder.' }
if (-not (Test-Path -LiteralPath (Split-Path -Parent $Output) -PathType Container)) { throw 'The destination parent folder does not exist.' }

# Prompt before creating a destination. The CLI also follows nested exec directives.
$cfgPath = Join-Path $Source 'server.cfg'
$needsSql = $false
if (-not $Sql -and (Test-Path -LiteralPath $cfgPath -PathType Leaf)) {
    $requirement = & $cli inspect-fivem-config $Source
    if ($LASTEXITCODE -ne 0 -or $requirement -notin @('mysql', 'none')) {
        throw 'Cannot inspect server.cfg and its included files. Check the configuration and CLI version.'
    }
    $needsSql = $requirement -eq 'mysql'
}
if ($needsSql -and -not $NonInteractive -and -not $DryRun) {
    $export = New-Object System.Windows.Forms.OpenFileDialog
    try {
        $export.Title = 'Select the MySQL data export for this server'
        $export.Filter = 'MySQL export (*.sql)|*.sql'
        $export.CheckFileExists = $true
        if ($export.ShowDialog() -ne [System.Windows.Forms.DialogResult]::OK) { return }
        $Sql = $export.FileName
    } finally { $export.Dispose() }
}
if ($Sql) {
    $Sql = Get-AbsolutePath $Sql
    if (-not (Test-Path -LiteralPath $Sql -PathType Leaf)) { throw 'The explicitly selected SQL dump does not exist.' }
}

$arguments = @('import-server', $Source, '--output', $Output, '--adapters', $adapters)
if ($Sql) { $arguments += @('--sql', $Sql) }
if (-not $NonInteractive -and -not $ScriptCharacters -and -not $DryRun) {
    $choice = [System.Windows.Forms.MessageBox]::Show(
        'Does the imported framework manage character selection? Choose Yes to disable the built-in creator for this server.',
        'Character selection', 'YesNoCancel', 'Question', 'Button2')
    if ($choice -eq [System.Windows.Forms.DialogResult]::Cancel) { return }
    $ScriptCharacters = $choice -eq [System.Windows.Forms.DialogResult]::Yes
}
if ($ScriptCharacters) { $arguments += '--script-characters' }
$arguments += @('--start', $server)
$report = Join-Path $Output 'compat-report.json'

if ($DryRun) {
    [pscustomobject]@{
        Executable = $cli
        Arguments = $arguments
        Report = $report
        NeedsSqlExport = [bool]$needsSql
    }
    return
}

$warning = "Imported scripts may run when the new server starts. Continue only if you trust the source scripts and have reviewed their contents.`n`nSource: $Source`nNew server: $Output`nAmericasM installation: $AmericasMRoot"
if ($NonInteractive) {
    if (-not $TrustScripts) { throw 'Noninteractive import and startup require -TrustScripts.' }
} else {
    $confirm = [System.Windows.Forms.MessageBox]::Show($warning, 'Import FiveM server', 'OKCancel', 'Warning')
    if ($confirm -ne [System.Windows.Forms.DialogResult]::OK) { return }
}

Write-Host "Compatibility report: $report"
& $cli @arguments
if ($LASTEXITCODE -ne 0) { throw "AmericasM import command exited with code $LASTEXITCODE." }
