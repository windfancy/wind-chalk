<#
.SYNOPSIS
    许可合规检查（§9.4）：不得把 artex（AGPL-3.0）代码复制进仓库。
.DESCRIPTION
    扫描 crates/、src/、web/ 的特征串（docs/ 允许提及，因为它只谈决策）。
#>
[CmdletBinding()]
param()

$ErrorActionPreference = "Stop"
$root = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$markers = @("ScopeSentry", "artex-0.7", "AGPL", "github.com/artex")
$scanDirs = @((Join-Path $root "crates"), (Join-Path $root "src"), (Join-Path $root "web"))
$hits = @()

foreach ($dir in $scanDirs) {
    if (-not (Test-Path $dir)) { continue }
    Get-ChildItem -Path $dir -Recurse -File -ErrorAction SilentlyContinue |
        Where-Object { $_.FullName -notmatch "\\target\\" } |
        ForEach-Object {
            $content = Get-Content -Raw -ErrorAction SilentlyContinue $_.FullName
            if ($null -eq $content) { return }
            foreach ($marker in $markers) {
                if ($content -match [regex]::Escape($marker)) {
                    $hits += "$($_.FullName) -> $marker"
                }
            }
        }
}

if ($hits.Count -gt 0) {
    Write-Host "发现禁止的特征串（AGPL 隔离被破坏）:" -ForegroundColor Red
    $hits | ForEach-Object { Write-Host "  $_" }
    exit 1
}
Write-Host "许可检查通过：源码目录无 AGPL/artex 特征串" -ForegroundColor Green
exit 0
