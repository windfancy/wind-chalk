<#
.SYNOPSIS
    开发期启动器：等价于 `cargo run -- <args>`（默认 serve @ 127.0.0.1:8888）。
.EXAMPLE
    ./scripts/dev.ps1
    ./scripts/dev.ps1 --port 8889
    ./scripts/dev.ps1 serve --home D:\tmp\wc-home --web-dir web
#>
[CmdletBinding()]
param(
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$Args
)

$ErrorActionPreference = "Stop"
Push-Location (Join-Path $PSScriptRoot "..")
try {
    if ($Args -and $Args.Count -gt 0) {
        cargo run -- @Args
    } else {
        cargo run -- serve
    }
} finally {
    Pop-Location
}
exit $LASTEXITCODE
