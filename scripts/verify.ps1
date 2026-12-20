<#
.SYNOPSIS
    质量闸门（§10.0 / §11）：fmt + clippy + test + 前端零构建检查。
.DESCRIPTION
    任一环节失败即以非零码退出。`-Quick` 跳过 release 构建检查。
#>
[CmdletBinding()]
param(
    [switch]$Quick
)

$ErrorActionPreference = "Stop"
$root = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
Push-Location $root
$failures = @()

function Step($name, [scriptblock]$action) {
    Write-Host "==> $name" -ForegroundColor Cyan
    & $action
    if ($LASTEXITCODE -ne 0) {
        $script:failures += $name
        Write-Host "    FAILED: $name" -ForegroundColor Red
    }
}

Step "cargo fmt --check" { cargo fmt --all -- --check }
Step "cargo clippy -D warnings" { cargo clippy --workspace --all-targets -- -D warnings }
Step "cargo test" { cargo test --workspace }
Step "architecture tests" { cargo test --test architecture }

Write-Host "==> web/ 零构建检查" -ForegroundColor Cyan
$web = Join-Path $root "web"
if (-not (Test-Path (Join-Path $web "index.html"))) {
    $failures += "web/index.html"
    Write-Host "    缺少 web/index.html" -ForegroundColor Red
}
foreach ($forbidden in @("package.json", "node_modules", "dist")) {
    if (Test-Path (Join-Path $web $forbidden)) {
        $failures += "web/$forbidden"
        Write-Host "    web/ 不应存在 $forbidden（零构建约束）" -ForegroundColor Red
    }
}
$node = Get-Command node -ErrorAction SilentlyContinue
if ($node) {
    Get-ChildItem -Path (Join-Path $web "js") -Recurse -Filter *.js -ErrorAction SilentlyContinue | ForEach-Object {
        & node --check $_.FullName
        if ($LASTEXITCODE -ne 0) {
            $failures += "node --check $($_.Name)"
            Write-Host "    语法检查失败: $($_.FullName)" -ForegroundColor Red
        }
    }
    Write-Host "    node --check 通过" -ForegroundColor Green

    # 相对 import 必须指向存在的文件（main.js 写成 ../api.js 会加载 404，整页按钮全死）
    $jsRoot = (Resolve-Path (Join-Path $web "js")).Path
    $badImports = @()
    Get-ChildItem -Path $jsRoot -Recurse -Filter *.js | ForEach-Object {
        $file = $_
        $content = Get-Content -Raw -Encoding UTF8 $file.FullName
        [regex]::Matches($content, 'from\s+"(\.\.?/[^"]+)"') | ForEach-Object {
            $target = $_.Groups[1].Value
            $full = [System.IO.Path]::GetFullPath((Join-Path $file.DirectoryName $target))
            if (-not (Test-Path $full)) {
                $rel = $file.FullName.Substring($jsRoot.Length).TrimStart('\')
                $badImports += "$rel -> $target"
            }
        }
    }
    if ($badImports.Count -gt 0) {
        $failures += "web imports"
        foreach ($item in $badImports) {
            Write-Host "    import 目标不存在: $item" -ForegroundColor Red
        }
    } else {
        Write-Host "    模块 import 路径全存在" -ForegroundColor Green
    }

    # 无浏览器启动冒烟：假 DOM + fetch 桩，把每个路由挂载一遗并点所有按钮（拓 import/启动期/点击时 ReferenceError）
    & node (Join-Path $root "scripts\web_smoke.mjs")
    if ($LASTEXITCODE -ne 0) {
        $failures += "web_smoke"
        Write-Host "    web_smoke 失败（前端启动或按钮点击报异常）" -ForegroundColor Red
    } else {
        Write-Host "    web_smoke 通过（全路由启动 + 按钮点击无异常）" -ForegroundColor Green
    }
} else {
    Write-Host "    未安装 node，跳过 JS 语法检查（以浏览器冒烟代替）" -ForegroundColor Yellow
}

if (-not $Quick) {
    Step "cargo build --release" { cargo build --release }
}

Pop-Location
if ($failures.Count -gt 0) {
    Write-Host ""
    Write-Host "verify 失败项: $($failures -join ', ')" -ForegroundColor Red
    exit 1
}
Write-Host ""
Write-Host "verify 全部通过" -ForegroundColor Green
exit 0
