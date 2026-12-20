<#
.SYNOPSIS
    打包备份源码（不含 target / .git / data），输出到 E:\github\wind-chalk-backups。
#>
[CmdletBinding()]
param(
    [string]$Destination = "E:\github\wind-chalk-backups"
)

$ErrorActionPreference = "Stop"
$root = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$stamp = Get-Date -Format "yyyy-MM-dd-HHmm"
$name = "wind-chalk-$stamp.zip"
New-Item -ItemType Directory -Force -Path $Destination | Out-Null
$zipPath = Join-Path $Destination $name

$excludeDirs = @("target", ".git", "data")
$staging = Join-Path ([System.IO.Path]::GetTempPath()) ("wc-backup-" + [Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $staging | Out-Null

Get-ChildItem -Path $root -Force | Where-Object { $excludeDirs -notcontains $_.Name } | ForEach-Object {
    Copy-Item -Path $_.FullName -Destination $staging -Recurse -Force
}

Compress-Archive -Path (Join-Path $staging "*") -DestinationPath $zipPath -Force
Remove-Item -Recurse -Force $staging

$size = [Math]::Round((Get-Item $zipPath).Length / 1KB, 1)
Write-Host "已备份: $zipPath ($size KiB)"
exit 0
