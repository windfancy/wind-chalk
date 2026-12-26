<#
.SYNOPSIS
    冒烟：用临时 home + 临时端口启动真实二进制，验证 M0/M1 交付面。
.DESCRIPTION
    M0：/api/health、/api/version、静态占位页、非法 Host 403、SSE 壳、第二实例 E_LOCKED、doctor、日志。
    M1：/api/auth/me 签发 CSRF、无 CSRF 写入 403、带 CSRF 建会话、模型 Profile 校验与密钥不回显、
        无激活 profile 发消息报 E_ROLE_PROFILE_MISSING、删除会话。
#>
[CmdletBinding()]
param(
    [int]$Port = 0,
    [switch]$KeepTemp
)

$ErrorActionPreference = "Stop"
# 真实二进制的 CLI 输出含中文；Windows PowerShell 5.1 默认按 ANSI 解码会乱码。
try { [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false) } catch {}
$root = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$exe = Join-Path $root "target\release\wind-chalk.exe"
if (-not (Test-Path $exe)) {
    $exe = Join-Path $root "target\debug\wind-chalk.exe"
}
if (-not (Test-Path $exe)) {
    Write-Host "找不到二进制，先跑 cargo build" -ForegroundColor Red
    exit 1
}
if ($Port -eq 0) {
    $Port = Get-Random -Minimum 20000 -Maximum 40000
}
$homeDir = Join-Path ([System.IO.Path]::GetTempPath()) ("wc-smoke-" + [Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $homeDir | Out-Null
$base = "http://127.0.0.1:$Port"
$failures = @()

function Check($name, [bool]$ok, $detail = "") {
    if ($ok) {
        Write-Host ("[PASS] {0}" -f $name) -ForegroundColor Green
    } else {
        Write-Host ("[FAIL] {0} {1}" -f $name, $detail) -ForegroundColor Red
        $script:failures += $name
    }
}

function Invoke-Api {
    param(
        [string]$Method = "GET",
        [string]$Path,
        $Body = $null,
        [hashtable]$Headers = @{}
    )
    $uri = "$base$Path"
    $params = @{
        Method          = $Method
        Uri             = $uri
        Headers         = $Headers
        UseBasicParsing = $true
        TimeoutSec      = 15
    }
    if ($null -ne $Body) {
        $params["Body"] = ($Body | ConvertTo-Json -Depth 8 -Compress)
        $params["ContentType"] = "application/json; charset=utf-8"
    }
    # 连接层错误（没有 HTTP 响应）在 Windows PowerShell 上偶发（keep-alive 复用），重试几次。
    for ($attempt = 0; $attempt -lt 3; $attempt++) {
        try {
            $response = Invoke-WebRequest @params
            return @{ Status = [int]$response.StatusCode; Text = $response.Content; Json = ($response.Content | ConvertFrom-Json -ErrorAction SilentlyContinue) }
        } catch {
            $status = 0
            $text = ""
            if ($_.Exception.Response) {
                $status = [int]$_.Exception.Response.StatusCode
            }
            if ($_.ErrorDetails -and $_.ErrorDetails.Message) {
                $text = $_.ErrorDetails.Message
            } elseif ($_.Exception.Response) {
                try {
                    $reader = New-Object System.IO.StreamReader($_.Exception.Response.GetResponseStream())
                    $text = $reader.ReadToEnd()
                } catch { }
            }
            if ($status -eq 0 -and $attempt -lt 2) {
                # 重试时关掉 keep-alive，避开 Windows PowerShell 的连接复用问题
                $params["DisableKeepAlive"] = $true
                Start-Sleep -Milliseconds 200
                continue
            }
            return @{ Status = $status; Text = $text; Json = ($text | ConvertFrom-Json -ErrorAction SilentlyContinue) }
        }
    }
}

Write-Host "启动: $exe serve --port $Port --home $homeDir"
$server = Start-Process -FilePath $exe -ArgumentList @("serve", "--port", "$Port", "--home", $homeDir, "--web-dir", (Join-Path $root "web")) -PassThru -WindowStyle Hidden

try {
    $ready = $false
    for ($i = 0; $i -lt 60; $i++) {
        Start-Sleep -Milliseconds 250
        try {
            $null = Invoke-WebRequest -Uri "$base/api/health" -UseBasicParsing -TimeoutSec 2
            $ready = $true
            break
        } catch { }
    }
    Check "server ready" $ready
    if (-not $ready) { throw "服务未在 15s 内就绪" }

    # ---------------- M0 ----------------
    $health = Invoke-RestMethod -Uri "$base/api/health" -TimeoutSec 5
    Check "health status ok" ($health.status -eq "ok")
    Check "health db ok" ($health.db.ok -eq $true) ("schema=" + $health.db.schema_version)
    Check "health loopback" ($health.server.loopback -eq $true)
    Check "secret key generated" ($health.key.present -eq $true)

    $version = Invoke-RestMethod -Uri "$base/api/version" -TimeoutSec 5
    Check "version endpoint" ($version.name -eq "wind-chalk")

    $index = Invoke-WebRequest -Uri "$base/" -UseBasicParsing -TimeoutSec 5
    Check "static index served" ($index.StatusCode -eq 200 -and $index.Content -match "wind-chalk")

    try {
        Invoke-WebRequest -Uri "$base/api/version" -Headers @{ Host = "evil.example.com" } -UseBasicParsing -TimeoutSec 5 | Out-Null
        Check "bad Host rejected" $false "请求竟然成功了"
    } catch {
        $code = $_.Exception.Response.StatusCode.value__
        Check "bad Host rejected (403)" ($code -eq 403) "status=$code"
    }

    $nope = Invoke-Api -Path "/api/nope"
    Check "unknown api 404" ($nope.Status -eq 404 -and $nope.Json.error.code -eq "E_NOT_FOUND") ("status=" + $nope.Status)

    $second = Start-Process -FilePath $exe -ArgumentList @("serve", "--port", "$($Port + 1)", "--home", $homeDir) -PassThru -WindowStyle Hidden -Wait
    Check "second instance refused (E_LOCKED)" ($second.ExitCode -ne 0) ("exit=" + $second.ExitCode)

    $doctor = & $exe doctor --home $homeDir
    Check "doctor runs" ($LASTEXITCODE -eq 0 -or $LASTEXITCODE -eq 1) ("exit=$LASTEXITCODE")

    # ---------------- M1 ----------------
    $me = Invoke-Api -Path "/api/auth/me"
    $csrf = $me.Json.csrfToken
    Check "auth/me returns csrf token" ($me.Status -eq 200 -and $csrf.Length -eq 32) ("status=" + $me.Status)
    Check "auth/me reports local admin" ($me.Json.user.name -eq "local" -and $me.Json.auth -eq "auto")

    $noCsrf = Invoke-Api -Method POST -Path "/api/sessions" -Body @{ title = "no csrf" }
    Check "write without csrf rejected (403)" ($noCsrf.Status -eq 403 -and $noCsrf.Json.error.code -eq "E_CSRF") ("status=" + $noCsrf.Status + " body=" + $noCsrf.Text)

    $csrfHeaders = @{ "X-WC-CSRF" = $csrf }
    $created = Invoke-Api -Method POST -Path "/api/sessions" -Body @{ title = "smoke session" } -Headers $csrfHeaders
    $sessionId = $created.Json.session.id
    Check "session created with csrf" ($created.Status -eq 201 -and $sessionId -like "s_*") ("status=" + $created.Status + " body=" + $created.Text)

    $listed = Invoke-Api -Path "/api/sessions"
    Check "session listed" ($listed.Json.sessions.Count -eq 1 -and $listed.Json.sessions[0].id -eq $sessionId)

    # 没有可用 profile 时发消息应报 E_ROLE_PROFILE_MISSING（而不是进运行后失败）
    $posted = Invoke-Api -Method POST -Path "/api/sessions/$sessionId/messages" -Headers $csrfHeaders -Body @{ content = "hello" }
    Check "message without any profile reports missing profile" ($posted.Status -eq 400 -and $posted.Json.error.code -eq "E_ROLE_PROFILE_MISSING") ("status=" + $posted.Status + " body=" + $posted.Text)

    $channel = Invoke-Api -Path "/api/sessions/$sessionId/channel"
    Check "channel endpoint reachable" ($channel.Status -eq 200 -and $channel.Json.count -eq 0) ("status=" + $channel.Status)

    # 本地 profile 缺少必需字段 → 逐字段校验失败
    $badProfile = Invoke-Api -Method POST -Path "/api/model-profiles" -Headers $csrfHeaders -Body @{
        name           = "local-bad"
        protocol       = "openai"
        base_url       = "http://127.0.0.1:8080/v1"
        model          = "m"
        caps           = @{ cache = "none" }
    }
    $fields = @()
    if ($badProfile.Json.error.details.problems) {
        $fields = $badProfile.Json.error.details.problems | ForEach-Object { $_.field }
    }
    Check "invalid local profile rejected with field errors" ($badProfile.Status -eq 400 -and ($fields -contains "context_window") -and ($fields -contains "caps.cache")) ("status=" + $badProfile.Status + " body=" + $badProfile.Text)

    # 合法 profile：密钥不回显
    $goodProfile = Invoke-Api -Method POST -Path "/api/model-profiles" -Headers $csrfHeaders -Body @{
        name               = "smoke-cloud"
        protocol           = "openai"
        base_url           = "https://api.example.com/v1"
        model              = "example-model"
        api_key            = "sk-smoke-secret-1234"
        context_window     = 128000
        model_max_context  = 128000
        caps               = @{ cache = "automatic" }
    }
    Check "profile created without echoing key" ($goodProfile.Status -eq 201 -and $goodProfile.Text -notmatch "sk-smoke-secret-1234" -and $goodProfile.Json.profile.has_key -eq $true) ("status=" + $goodProfile.Status + " body=" + $goodProfile.Text)

    $keyLeak = Select-String -Path (Join-Path $homeDir "logs\wind-chalk.log") -Pattern "sk-smoke-secret-1234" -ErrorAction SilentlyContinue
    Check "api key not in logs" ($null -eq $keyLeak)

    # 没有激活 profile → 不再验证（上面已测）
    # ---------------- M2 ----------------
    $settings = Invoke-Api -Path "/api/settings"
    $percentItem = $settings.Json.items | Where-Object { $_.key -eq "context.compaction.percent" }
    Check "settings lists compaction threshold" ($settings.Status -eq 200 -and $percentItem.value -eq 80 -and $percentItem.max -eq 95) ("status=" + $settings.Status)
    $notifyItem = $settings.Json.items | Where-Object { $_.key -eq "notify.enabled" }
    $llmRecordItem = $settings.Json.items | Where-Object { $_.key -eq "llm.records.enabled" }
    Check "settings lists notify and llm record switches" ($null -ne $notifyItem -and $null -ne $llmRecordItem) ("status=" + $settings.Status)

    $badSetting = Invoke-Api -Method PUT -Path "/api/settings" -Headers $csrfHeaders -Body @{ patch = @{ "context.compaction.percent" = 99 } }
    Check "settings rejects out-of-range value" ($badSetting.Status -eq 400 -and $badSetting.Json.error.field -eq "context.compaction.percent") ("status=" + $badSetting.Status)

    $goodSetting = Invoke-Api -Method PUT -Path "/api/settings" -Headers $csrfHeaders -Body @{ patch = @{ "context.compaction.percent" = 70 } }
    $updatedItem = $goodSetting.Json.items | Where-Object { $_.key -eq "context.compaction.percent" }
    Check "settings accepts valid value" ($goodSetting.Status -eq 200 -and $updatedItem.value -eq 70 -and $updatedItem.source -eq "db") ("status=" + $goodSetting.Status)

    $badRole = Invoke-Api -Method PUT -Path "/api/roles" -Headers $csrfHeaders -Body @{ bindings = @(@{ role = "executor"; profile = "ghost"; fallbacks = @() }) }
    Check "roles rejects unknown profile" ($badRole.Status -eq 400 -and $badRole.Json.error.field -eq "roles.executor.profile") ("status=" + $badRole.Status + " body=" + $badRole.Text)

    $goodRole = Invoke-Api -Method PUT -Path "/api/roles" -Headers $csrfHeaders -Body @{ bindings = @(@{ role = "executor"; profile = "smoke-cloud"; fallbacks = @() }) }
    Check "roles accepts valid binding" ($goodRole.Status -eq 200 -and ($goodRole.Json.bindings | Measure-Object).Count -eq 1) ("status=" + $goodRole.Status + " body=" + $goodRole.Text)

    $chains = Invoke-Api -Path "/api/roles"
    $executorChain = $chains.Json.chains | Where-Object { $_.role -eq "executor" }
    Check "roles reports resolved chain" ($chains.Status -eq 200 -and $executorChain.chain -contains "smoke-cloud") ("status=" + $chains.Status)

    $usage = Invoke-Api -Path "/api/usage"
    Check "usage endpoint reachable" ($usage.Status -eq 200 -and $null -ne $usage.Json.totals) ("status=" + $usage.Status)

    # ---------------- M3 ----------------
    $plan = Invoke-Api -Path "/api/sessions/$sessionId/plan"
    Check "plan endpoint reachable (empty before any plan)" ($plan.Status -eq 200 -and $null -eq $plan.Json.plan) ("status=" + $plan.Status)

    $exploration = Invoke-Api -Path "/api/sessions/$sessionId/exploration"
    Check "exploration endpoint reachable" ($exploration.Status -eq 200 -and $null -ne $exploration.Json.coverage -and ($exploration.Json.facts | Measure-Object).Count -eq 0) ("status=" + $exploration.Status + " body=" + $exploration.Text)

    $evidence = Invoke-Api -Path "/api/sessions/$sessionId/evidence"
    Check "evidence endpoint reachable" ($evidence.Status -eq 200 -and ($evidence.Json.evidence | Measure-Object).Count -eq 0) ("status=" + $evidence.Status)

    $missingEvidence = Invoke-Api -Path "/api/evidence/ev_missing/raw"
    Check "unknown evidence is 404" ($missingEvidence.Status -eq 404) ("status=" + $missingEvidence.Status)

    $missingRun = Invoke-Api -Path "/api/runs/r_missing/replay"
    Check "unknown run replay is 404" ($missingRun.Status -eq 404) ("status=" + $missingRun.Status)

    # 导出：直接取 zip 字节（Invoke-WebRequest 保持原始响应）
    $exportPath = Join-Path $homeDir "export-smoke.zip"
    Invoke-WebRequest -Method POST -Uri "$base/api/sessions/$sessionId/export" -Headers $csrfHeaders -OutFile $exportPath -UseBasicParsing -TimeoutSec 30
    $zipOk = (Test-Path $exportPath) -and ((Get-Item $exportPath).Length -gt 100)
    $magic = ""
    if ($zipOk) {
        $bytes = [System.IO.File]::ReadAllBytes($exportPath)
        $magic = [System.Text.Encoding]::ASCII.GetString($bytes[0..1])
    }
    Check "export returns a zip archive" ($zipOk -and $magic -eq "PK") ("size=" + $(if (Test-Path $exportPath) { (Get-Item $exportPath).Length } else { 0 }) + " magic=" + $magic)

    $savedExports = Get-ChildItem (Join-Path $homeDir "data\exports") -Filter *.zip -ErrorAction SilentlyContinue
    Check "export file saved in data/exports" (($savedExports | Measure-Object).Count -ge 1)

    # M7：CLI 子命令 export / import / gc（用真实二进制）
    $cliExportZip = Join-Path $homeDir "cli-export.zip"
    $exportOut = & $exe export --session $sessionId --home $homeDir --out $cliExportZip 2>&1 | Out-String
    $exportOk = ($LASTEXITCODE -eq 0) -and (Test-Path $cliExportZip) -and ((Get-Item $cliExportZip).Length -gt 100)
    Check "cli export writes zip" $exportOk ("exit=" + $LASTEXITCODE + " out=" + $exportOut.Trim())

    $cliHome = Join-Path $homeDir "cli-import-home"
    $importOut = & $exe import --file $cliExportZip --home $cliHome 2>&1 | Out-String
    $importOk = ($LASTEXITCODE -eq 0) -and ($importOut -match "import session=s_")
    Check "cli import restores session into another home" $importOk ("exit=" + $LASTEXITCODE + " out=" + $importOut.Trim())

    $gcOut = & $exe gc --home $cliHome 2>&1 | Out-String
    $gcOk = ($LASTEXITCODE -eq 0) -and ($gcOut -match "evidence_rows=\d+")
    Check "cli gc runs" $gcOk ("exit=" + $LASTEXITCODE + " out=" + $gcOut.Trim())

    $deleted = Invoke-Api -Method DELETE -Path "/api/sessions/$sessionId" -Headers $csrfHeaders
    Check "session deleted" ($deleted.Status -eq 200 -and $deleted.Json.deleted -eq $true)

    # ---------------- M4 ----------------
    $approvals = Invoke-Api -Path "/api/approvals"
    Check "approvals endpoint reachable (empty when idle)" ($approvals.Status -eq 200 -and ($approvals.Json.approvals | Measure-Object).Count -eq 0) ("status=" + $approvals.Status)

    $missingApproval = Invoke-Api -Method POST -Path "/api/approvals/ap_missing/decide" -Headers $csrfHeaders -Body @{ decision = "allow_once"; args_hash = "deadbeef" }
    Check "unknown approval decide is 404" ($missingApproval.Status -eq 404) ("status=" + $missingApproval.Status)

    $badDecide = Invoke-Api -Method POST -Path "/api/approvals/ap_missing/decide" -Headers $csrfHeaders -Body @{ decision = "maybe"; args_hash = "x" }
    Check "bad approval decision is 400" ($badDecide.Status -eq 400 -and $badDecide.Json.error.field -eq "decision") ("status=" + $badDecide.Status)

    $trust0 = Invoke-Api -Path "/api/trust"
    Check "trust endpoint reachable" ($trust0.Status -eq 200 -and $null -ne $trust0.Json.trusted) ("status=" + $trust0.Status)

    $trustDir = Join-Path $homeDir "trust-target"
    New-Item -ItemType Directory -Force -Path $trustDir | Out-Null
    $trusted = Invoke-Api -Method PUT -Path "/api/trust" -Headers $csrfHeaders -Body @{ dir = $trustDir; approve = $true }
    $trustedCount = ($trusted.Json.trusted | Measure-Object).Count
    Check "trust approve records dir with digest" ($trusted.Status -eq 200 -and $trustedCount -ge 1 -and $trusted.Json.trusted[-1].sha256.Length -eq 64) ("status=" + $trusted.Status + " count=" + $trustedCount)

    $revoked = Invoke-Api -Method PUT -Path "/api/trust" -Headers $csrfHeaders -Body @{ dir = $trustDir; approve = $false }
    Check "trust revoke removes dir" ($revoked.Status -eq 200 -and ($revoked.Json.trusted | Measure-Object).Count -lt $trustedCount) ("status=" + $revoked.Status)

    $badTrust = Invoke-Api -Method PUT -Path "/api/trust" -Headers $csrfHeaders -Body @{ dir = "  "; approve = $true }
    Check "trust rejects empty dir" ($badTrust.Status -eq 400) ("status=" + $badTrust.Status)

    $me = Invoke-Api -Path "/api/auth/me"
    Check "auth/me reports auto mode without login" ($me.Status -eq 200 -and $me.Json.auth_required -eq $false -and $me.Json.authenticated -eq $true -and $me.Json.via -eq "local") ("status=" + $me.Status + " body=" + $me.Text)

    $setupBlocked = Invoke-Api -Method POST -Path "/api/setup" -Headers $csrfHeaders -Body @{ username = "admin"; password = "correct-horse-1"; setup_token = "x" }
    Check "setup is refused in loopback auto mode" ($setupBlocked.Status -eq 403 -and $setupBlocked.Json.error.code -eq "E_FORBIDDEN") ("status=" + $setupBlocked.Status)

    $autoLogin = Invoke-Api -Method POST -Path "/api/auth/login" -Headers $csrfHeaders -Body @{ username = "local"; password = "anything" }
    Check "login in auto mode returns local user" ($autoLogin.Status -eq 200 -and $autoLogin.Json.user.name -eq "local") ("status=" + $autoLogin.Status)

    $autoLogout = Invoke-Api -Method POST -Path "/api/auth/logout" -Headers $csrfHeaders -Body @{ }
    Check "logout endpoint reachable" ($autoLogout.Status -eq 200 -and $autoLogout.Json.loggedOut -eq $true) ("status=" + $autoLogout.Status)

    $questions = Invoke-Api -Path "/api/questions"
    Check "questions endpoint reachable (empty when idle)" ($questions.Status -eq 200 -and ($questions.Json.questions | Measure-Object).Count -eq 0) ("status=" + $questions.Status)

    $missingQuestion = Invoke-Api -Method POST -Path "/api/questions/q_missing/answer" -Headers $csrfHeaders -Body @{ answer = "A" }
    Check "unknown question answer is 404" ($missingQuestion.Status -eq 404) ("status=" + $missingQuestion.Status)

    $emptyAnswer = Invoke-Api -Method POST -Path "/api/questions/q_missing/answer" -Headers $csrfHeaders -Body @{ answer = "   " }
    Check "empty question answer is 400" ($emptyAnswer.Status -eq 400 -and $emptyAnswer.Json.error.field -eq "answer") ("status=" + $emptyAnswer.Status)

    $memory = Invoke-Api -Path "/api/memory"
    Check "memory endpoint reachable (empty at start)" ($memory.Status -eq 200 -and ($memory.Json.entries | Measure-Object).Count -eq 0) ("status=" + $memory.Status)

    $memCreated = Invoke-Api -Method POST -Path "/api/memory" -Headers $csrfHeaders -Body @{ text = "smoke: 提交前先跑 cargo fmt"; kind = "convention" }
    $memId = $memCreated.Json.entry.id
    Check "memory remember returns accepted entry" ($memCreated.Status -eq 201 -and $memCreated.Json.entry.status -eq "accepted" -and $memCreated.Json.entry.scope -eq "long_term") ("status=" + $memCreated.Status + " body=" + $memCreated.Text)

    $memDup = Invoke-Api -Method POST -Path "/api/memory" -Headers $csrfHeaders -Body @{ text = "smoke: 提交前先跑 cargo fmt"; scope = "daily" }
    Check "memory rejects same fact in another scope (409 + move hint)" ($memDup.Status -eq 409 -and $memDup.Json.error.message -like "*move*") ("status=" + $memDup.Status)

    $memRelate = Invoke-Api -Method POST -Path "/api/memory/relate" -Headers $csrfHeaders -Body @{ subject = "api"; predicate = "depends-on"; object = "db" }
    Check "memory relate creates edge" ($memRelate.Status -eq 201 -and $memRelate.Json.entry.kind -eq "relation") ("status=" + $memRelate.Status)

    $memGraph = Invoke-Api -Path "/api/memory/graph"
    Check "memory graph lists edges and nodes" ($memGraph.Status -eq 200 -and ($memGraph.Json.edges | Measure-Object).Count -eq 1 -and ($memGraph.Json.nodes | Measure-Object).Count -ge 2) ("status=" + $memGraph.Status)

    $memDeleted = Invoke-Api -Method DELETE -Path "/api/memory/$memId" -Headers $csrfHeaders
    Check "memory delete works" ($memDeleted.Status -eq 200 -and $memDeleted.Json.deleted -eq $true) ("status=" + $memDeleted.Status)

    $skills = Invoke-Api -Path "/api/skills"
    Check "skills endpoint reachable" ($skills.Status -eq 200 -and $null -ne $skills.Json.resources) ("status=" + $skills.Status)

    $tplSaved = Invoke-Api -Method POST -Path "/api/prompt-templates" -Headers $csrfHeaders -Body @{ name = "smoke-tpl"; content = "---`ndescription: smoke`n---`n{args}"; scope = "global" }
    Check "prompt template saved" ($tplSaved.Status -eq 201 -and $tplSaved.Json.saved -eq $true) ("status=" + $tplSaved.Status)

    $tplList = Invoke-Api -Path "/api/prompt-templates"
    Check "prompt template listed" ($tplList.Status -eq 200 -and (($tplList.Json.resources | Where-Object { $_.name -eq "smoke-tpl" }) | Measure-Object).Count -eq 1) ("status=" + $tplList.Status)

    $tplDeleted = Invoke-Api -Method DELETE -Path "/api/prompt-templates/smoke-tpl" -Headers $csrfHeaders
    Check "prompt template deleted" ($tplDeleted.Status -eq 200 -and $tplDeleted.Json.deleted -eq $true) ("status=" + $tplDeleted.Status)

    $attSession = Invoke-Api -Method POST -Path "/api/sessions" -Headers $csrfHeaders -Body @{ title = "attachments" }
    $attSessionId = $attSession.Json.session.id
    $attPath = "/api/sessions/$attSessionId/attachments?name=smoke.md&mime=text/markdown"
    $attResponse = Invoke-WebRequest -Method POST -Uri "$base$attPath" -Headers $csrfHeaders -ContentType "text/markdown" -Body ([System.Text.Encoding]::UTF8.GetBytes("# smoke\nhello")) -UseBasicParsing -TimeoutSec 15
    $attJson = $attResponse.Content | ConvertFrom-Json
    Check "attachment upload returns metadata" ($attResponse.StatusCode -eq 201 -and $attJson.attachment_id -like "att_*" -and $attJson.sha256.Length -eq 64) ("status=" + $attResponse.StatusCode)

    $attList = Invoke-Api -Path "/api/sessions/$attSessionId/attachments"
    Check "attachment listed" ($attList.Status -eq 200 -and ($attList.Json.attachments | Measure-Object).Count -eq 1) ("status=" + $attList.Status)

    # 附件原件是纯文本而不是 JSON，不能用 Invoke-Api（它会尝试解析 JSON）
    $attRaw = Invoke-WebRequest -Uri "$base/api/attachments/$($attJson.attachment_id)/raw" -UseBasicParsing -TimeoutSec 15
    Check "attachment raw download works" ($attRaw.StatusCode -eq 200 -and $attRaw.Content -match "smoke") ("status=" + $attRaw.StatusCode)

    $attDeleted = Invoke-Api -Method DELETE -Path "/api/sessions/$attSessionId" -Headers $csrfHeaders
    Check "attachment session deleted" ($attDeleted.Status -eq 200) ("status=" + $attDeleted.Status)

    $catalog = Invoke-Api -Path "/api/catalog/models"
    Check "catalog models reachable" ($catalog.Status -eq 200 -and ($catalog.Json.models | Measure-Object).Count -ge 1) ("status=" + $catalog.Status)

    $disableRead = Invoke-Api -Method PATCH -Path "/api/tools/read" -Headers $csrfHeaders -Body @{ enabled = $false }
    Check "tool can be disabled via PATCH /api/tools/read" ($disableRead.Status -eq 200 -and $disableRead.Json.enabled -eq $false) ("status=" + $disableRead.Status)
    $toolsAfter = Invoke-Api -Path "/api/tools"
    Check "disabled tool shows enabled=false" ((($toolsAfter.Json.builtin | Where-Object { $_.name -eq "read" }).enabled) -eq $false) ("body=" + $toolsAfter.Text.Substring(0, [Math]::Min(120, $toolsAfter.Text.Length)))
    $enableRead = Invoke-Api -Method PATCH -Path "/api/tools/read" -Headers $csrfHeaders -Body @{ enabled = $true }
    Check "tool can be re-enabled" ($enableRead.Status -eq 200 -and $enableRead.Json.enabled -eq $true) ("status=" + $enableRead.Status)

    $policyRead = Invoke-Api -Method PATCH -Path "/api/tools/read" -Headers $csrfHeaders -Body @{ approval = "require"; risk = "high" }
    Check "tool approval/risk policy can be set" ($policyRead.Status -eq 200 -and $policyRead.Json.approval -eq "require" -and $policyRead.Json.policy_risk -eq "high") ("status=" + $policyRead.Status + " body=" + $policyRead.Text)
    $policyClear = Invoke-Api -Method PATCH -Path "/api/tools/read" -Headers $csrfHeaders -Body @{ approval = "inherit"; risk = $null }
    Check "tool policy can be cleared" ($policyClear.Status -eq 200 -and $policyClear.Json.approval -eq "inherit") ("status=" + $policyClear.Status)

    $fsList = Invoke-Api -Path "/api/fs/list"
    Check "fs list reachable" ($fsList.Status -eq 200 -and $null -ne $fsList.Json.entries) ("status=" + $fsList.Status)

    $probe = Invoke-Api -Method POST -Path "/api/cli-tools/probe" -Headers $csrfHeaders -Body @{ command = $exe }
    Check "cli-tool probe returns suggestions" ($probe.Status -eq 200 -and $probe.Json.name -and $null -ne $probe.Json.params) ("status=" + $probe.Status + " body=" + $probe.Text.Substring(0, [Math]::Min(160, $probe.Text.Length)))

    $cwdSession = Invoke-Api -Method POST -Path "/api/sessions" -Headers $csrfHeaders -Body @{ title = "cwd" }
    $cwdSessionId = $cwdSession.Json.session.id
    $cwdDir = Join-Path $homeDir "ui-work"
    New-Item -ItemType Directory -Force -Path $cwdDir | Out-Null
    $cwdUnbound = Invoke-Api -Method PATCH -Path "/api/sessions/$cwdSessionId" -Headers $csrfHeaders -Body @{ cwd = $cwdDir }
    Check "session cwd rejects unbound folder" ($cwdUnbound.Status -eq 400) ("status=" + $cwdUnbound.Status)
    $wsBind = Invoke-Api -Method POST -Path "/api/workspaces" -Headers $csrfHeaders -Body @{ name = "smoke-ws"; root_path = $cwdDir }
    $wsId = $wsBind.Json.workspace.id
    $cwdPatch = Invoke-Api -Method PATCH -Path "/api/sessions/$cwdSessionId" -Headers $csrfHeaders -Body @{ cwd = $cwdDir }
    $cwdActual = ($cwdPatch.Json.session.cwd -replace '\\', '/').TrimEnd('/')
    $cwdExpected = ($cwdDir -replace '\\', '/').TrimEnd('/')
    Check "session cwd can be changed to bound workspace" ($wsBind.Status -eq 201 -and $cwdPatch.Status -eq 200 -and $cwdActual -eq $cwdExpected) ("status=" + $cwdPatch.Status + " body=" + $cwdPatch.Text)
    $cwdDelete = Invoke-Api -Method DELETE -Path "/api/sessions/$cwdSessionId" -Headers $csrfHeaders
    $wsDel = if ($wsId) { Invoke-Api -Method DELETE -Path "/api/workspaces/$wsId" -Headers $csrfHeaders } else { @{ Status = 0 } }
    Check "cwd session deleted" ($cwdDelete.Status -eq 200 -and $wsDel.Status -eq 200) ("status=" + $cwdDelete.Status + "/" + $wsDel.Status)

    $healthPaths = Invoke-Api -Path "/api/health"
    Check "health exposes paths (db_file)" ($healthPaths.Status -eq 200 -and $healthPaths.Json.paths.db_file -match "wind-chalk\.db") ("status=" + $healthPaths.Status)

    $badPick = Invoke-Api -Method POST -Path "/api/fs/pick" -Headers $csrfHeaders -Body @{ kind = "bogus" }
    Check "fs pick validates kind without opening dialog" ($badPick.Status -eq 400) ("status=" + $badPick.Status)

    $migrateTarget = Join-Path $homeDir "migrated\wind-chalk-copy.db"
    $migrate = Invoke-Api -Method POST -Path "/api/db/migrate" -Headers $csrfHeaders -Body @{ path = $migrateTarget }
    $configFile = Join-Path $homeDir "config.json"
    $configHasDb = (Test-Path $configFile) -and ((Get-Content -Raw -Encoding UTF8 $configFile) -match 'db_path')
    Check "db migrate copies snapshot and writes config.json" ($migrate.Status -eq 200 -and $migrate.Json.restart_required -eq $true -and (Test-Path $migrateTarget) -and $configHasDb) ("status=" + $migrate.Status + " body=" + $migrate.Text.Substring(0, [Math]::Min(160, $migrate.Text.Length)))

    $badRules = Invoke-Api -Method PUT -Path "/api/settings" -Headers $csrfHeaders -Body @{ patch = @{ "tools.approval_rules" = "not json" } }
    Check "settings rejects malformed approval rules" ($badRules.Status -eq 400) ("status=" + $badRules.Status)

    $logs = Invoke-Api -Path "/api/logs?tail=20"
    Check "logs endpoint reachable" ($logs.Status -eq 200 -and $null -ne $logs.Json.lines) ("status=" + $logs.Status)

    $tools = Invoke-Api -Path "/api/tools"
    Check "tools endpoint lists builtin tools" ($tools.Status -eq 200 -and (($tools.Json.builtin | Where-Object { $_.name -eq "read" }) | Measure-Object).Count -eq 1) ("status=" + $tools.Status)

    $cliSaved = Invoke-Api -Method POST -Path "/api/cli-tools" -Headers $csrfHeaders -Body @{ name = "smoke-echo"; command = "echo"; args = @("hi"); risk = "low"; scope = "global" }
    Check "cli-tool saved" ($cliSaved.Status -eq 201 -and $cliSaved.Json.saved -eq $true) ("status=" + $cliSaved.Status)

    $cliList = Invoke-Api -Path "/api/cli-tools"
    Check "cli-tool listed and active" ($cliList.Status -eq 200 -and (($cliList.Json.tools | Where-Object { $_.name -eq "smoke-echo" -and $_.active -eq $true }) | Measure-Object).Count -eq 1) ("status=" + $cliList.Status)

    # 多模型同时激活（建两个临时 profile，不依赖之前步骤的激活状态）
    $altCreated = Invoke-Api -Method POST -Path "/api/model-profiles" -Headers $csrfHeaders -Body @{ name = "smoke-alt"; protocol = "openai"; base_url = "https://api.example.com/v1"; model = "alt"; caps = @{ cache = "automatic" } }
    $altId = $altCreated.Json.profile.id
    $alt2Created = Invoke-Api -Method POST -Path "/api/model-profiles" -Headers $csrfHeaders -Body @{ name = "smoke-alt2"; protocol = "openai"; base_url = "https://api.example.com/v1"; model = "alt2"; caps = @{ cache = "automatic" } }
    $alt2Id = $alt2Created.Json.profile.id
    $altAct = Invoke-Api -Method POST -Path "/api/model-profiles/$altId/activate" -Headers $csrfHeaders -Body @{}
    $alt2Act = Invoke-Api -Method POST -Path "/api/model-profiles/$alt2Id/activate" -Headers $csrfHeaders -Body @{}
    $profilesNow = Invoke-Api -Path "/api/model-profiles"
    Check "multiple profiles active simultaneously" ($altAct.Status -eq 200 -and $alt2Act.Status -eq 200 -and ($profilesNow.Json.active_names -contains "smoke-alt") -and ($profilesNow.Json.active_names -contains "smoke-alt2") -and $profilesNow.Json.active -eq "smoke-alt2") ("active_names=" + ($profilesNow.Json.active_names -join ","))
    $alt2Deact = Invoke-Api -Method DELETE -Path "/api/model-profiles/$alt2Id/activate" -Headers $csrfHeaders
    $profilesAfter = Invoke-Api -Path "/api/model-profiles"
    Check "profile can be deactivated individually" ($alt2Deact.Status -eq 200 -and ($profilesAfter.Json.active_names -contains "smoke-alt") -and ($profilesAfter.Json.active_names -notcontains "smoke-alt2")) ("active_names=" + ($profilesAfter.Json.active_names -join ","))
    $altDeact = Invoke-Api -Method DELETE -Path "/api/model-profiles/$altId/activate" -Headers $csrfHeaders
    $altDeleted = Invoke-Api -Method DELETE -Path "/api/model-profiles/$altId" -Headers $csrfHeaders
    $alt2Deleted = Invoke-Api -Method DELETE -Path "/api/model-profiles/$alt2Id" -Headers $csrfHeaders
    Check "alt profiles cleaned up" ($altDeact.Status -eq 200 -and $altDeleted.Status -eq 200 -and $alt2Deleted.Status -eq 200) ("statuses=" + $altDeact.Status + "/" + $altDeleted.Status + "/" + $alt2Deleted.Status)

    # 任务白板：添加 → 下发 → 进行中 → 执行完成；情报共享；多智能体/已启用工具可见
    $boardSession = Invoke-Api -Method POST -Path "/api/sessions" -Headers $csrfHeaders -Body @{ title = "board" }
    $boardSid = $boardSession.Json.session.id
    $taskAdd = Invoke-Api -Method POST -Path "/api/sessions/$boardSid/tasks" -Headers $csrfHeaders -Body @{ title = "smoke task"; acceptance = "echo ok"; owner = "executor" }
    $taskId = $taskAdd.Json.task.id
    Check "board task created" ($taskAdd.Status -eq 201 -and $taskId -and $taskAdd.Json.task.status -eq "pending") ("status=" + $taskAdd.Status)
    $t1 = Invoke-Api -Method PATCH -Path "/api/tasks/$taskId" -Headers $csrfHeaders -Body @{ status = "dispatched" }
    $t2 = Invoke-Api -Method PATCH -Path "/api/tasks/$taskId" -Headers $csrfHeaders -Body @{ status = "in_progress" }
    $t3 = Invoke-Api -Method PATCH -Path "/api/tasks/$taskId" -Headers $csrfHeaders -Body @{ status = "done"; result_summary = "smoke result"; review_note = "ok" }
    Check "board task goes through dispatch/status/done" ($t1.Status -eq 200 -and $t2.Status -eq 200 -and $t3.Status -eq 200 -and $t3.Json.task.status -eq "done") ("statuses=" + $t1.Status + "/" + $t2.Status + "/" + $t3.Status)
    $findingAdd = Invoke-Api -Method POST -Path "/api/sessions/$boardSid/findings" -Headers $csrfHeaders -Body @{ kind = "insight"; content = "smoke intel" }
    Check "board finding shared" ($findingAdd.Status -eq 201 -and $findingAdd.Json.finding.content -eq "smoke intel") ("status=" + $findingAdd.Status)
        $findingId = $findingAdd.Json.finding.id
    $badVerify = Invoke-Api -Method PATCH -Path "/api/findings/$findingId/verification" -Headers $csrfHeaders -Body @{ status = "verified"; poe_level = "exploit" }
    Check "finding verified without note/evidence rejected" ($badVerify.Status -eq 400) ("status=" + $badVerify.Status)
    $verify = Invoke-Api -Method PATCH -Path "/api/findings/$findingId/verification" -Headers $csrfHeaders -Body @{ status = "verified"; poe_level = "exploit"; note = "smoke verify" }
    Check "finding verification and POE saved" ($verify.Status -eq 200 -and $verify.Json.finding.verification_status -eq "verified" -and $verify.Json.finding.poe_level -eq "exploit") ("status=" + $verify.Status + " body=" + $verify.Text)
    $retest = Invoke-Api -Method POST -Path "/api/findings/$findingId/retest" -Headers $csrfHeaders -Body @{ instruction = "smoke retest" }
    Check "finding retest creates task" ($retest.Status -eq 201 -and $retest.Json.finding.verification_status -eq "needs_retest" -and $retest.Json.finding.retest_count -eq 1 -and $retest.Json.task.status -eq "pending") ("status=" + $retest.Status + " body=" + $retest.Text)
    $verifyHistory = Invoke-Api -Path "/api/findings/$findingId/verifications"
    Check "finding verification history listed" ($verifyHistory.Status -eq 200 -and $verifyHistory.Json.verifications.Count -ge 2) ("status=" + $verifyHistory.Status)
    $scopeGet = Invoke-Api -Path "/api/sessions/$boardSid/scope"
    $scopePut = Invoke-Api -Method PUT -Path "/api/sessions/$boardSid/scope" -Headers $csrfHeaders -Body @{ targets = @("example.com", "*.internal.test") }
    Check "session target scope override works" ($scopeGet.Status -eq 200 -and $scopeGet.Json.inherited -eq $true -and $scopePut.Status -eq 200 -and $scopePut.Json.inherited -eq $false -and $scopePut.Json.effective_targets.Count -eq 2) ("status=" + $scopePut.Status)
    $scopeDel = Invoke-Api -Method DELETE -Path "/api/sessions/$boardSid/scope" -Headers $csrfHeaders
    Check "session target scope cleared" ($scopeDel.Status -eq 200 -and $scopeDel.Json.inherited -eq $true) ("status=" + $scopeDel.Status)
    $approvalHistory = Invoke-Api -Path "/api/approvals/history?session_id=$boardSid"
    Check "approval history endpoint reachable" ($approvalHistory.Status -eq 200 -and $null -ne $approvalHistory.Json.decisions) ("status=" + $approvalHistory.Status)

$board = Invoke-Api -Path "/api/sessions/$boardSid/board"
    $echoTool = $board.Json.tools | Where-Object { $_.name -eq "smoke-echo" }
    Check "board shows task, finding, agents and enabled CLI-tool manifest" ($board.Status -eq 200 -and $board.Json.tasks.Count -ge 1 -and $board.Json.findings.Count -eq 1 -and $board.Json.agents.Count -ge 7 -and $echoTool.command -eq "echo" -and $echoTool.args[0] -eq "hi" -and $null -ne $board.Json.subagents) ("status=" + $board.Status + " tools=" + ($board.Json.tools | ForEach-Object { $_.name }) -join ",")
    $badSub = Invoke-Api -Method POST -Path "/api/sessions/$boardSid/subagents" -Headers $csrfHeaders -Body @{ title = ""; instruction = "" }
    Check "subagent spawn validates required fields" ($badSub.Status -eq 400) ("status=" + $badSub.Status)
    $subTraces = Invoke-Api -Path "/api/sessions/$boardSid/subagents/traces?q=smoke"
    Check "subagent trace search reachable" ($subTraces.Status -eq 200 -and $null -ne $subTraces.Json.matches) ("status=" + $subTraces.Status)

    # 资产管理（0.3.5 全局资产库，与会话剥离）：登记 → 改名称 → 加事实 → 列表 → 删事实 → 删资产
    $assetAdd = Invoke-Api -Method POST -Path "/api/assets" -Headers $csrfHeaders -Body @{ kind = "endpoint"; value = "https://example.com/admin"; label = "smoke asset" }
    $assetId = $assetAdd.Json.asset.id
    Check "asset created" ($assetAdd.Status -eq 201 -and $assetId -and $assetAdd.Json.asset.kind -eq "endpoint") ("status=" + $assetAdd.Status)
    $assetPatch = Invoke-Api -Method PATCH -Path "/api/assets/$assetId" -Headers $csrfHeaders -Body @{ label = "smoke asset renamed" }
    $assetFact = Invoke-Api -Method POST -Path "/api/assets/$assetId/facts" -Headers $csrfHeaders -Body @{ fact_type = "fingerprint"; value = "nginx/1.24" }
    $assetFactId = $assetFact.Json.fact.id
    $assetList = Invoke-Api -Path "/api/assets?kind=endpoint"
    $assetItem = @($assetList.Json.assets | Where-Object { $_.id -eq $assetId })[0]
    Check "asset listed with facts" ($assetPatch.Status -eq 200 -and $assetFact.Status -eq 201 -and $assetList.Status -eq 200 -and $assetItem.label -eq "smoke asset renamed" -and @($assetItem.asset_facts | Where-Object { $_.value -eq "nginx/1.24" }).Count -ge 1) ("statuses=" + $assetPatch.Status + "/" + $assetFact.Status + "/" + $assetList.Status)
    $factDel = Invoke-Api -Method DELETE -Path "/api/assets/$assetId/facts/$assetFactId" -Headers $csrfHeaders
    $assetDel = Invoke-Api -Method DELETE -Path "/api/assets/$assetId" -Headers $csrfHeaders
    Check "asset fact and asset deleted" ($factDel.Status -eq 200 -and $assetDel.Status -eq 200) ("statuses=" + $factDel.Status + "/" + $assetDel.Status)

    $taskDel = Invoke-Api -Method DELETE -Path "/api/tasks/$taskId" -Headers $csrfHeaders
    $boardSessDel = Invoke-Api -Method DELETE -Path "/api/sessions/$boardSid" -Headers $csrfHeaders
    Check "board cleanup ok" ($taskDel.Status -eq 200 -and $boardSessDel.Status -eq 200) ("statuses=" + $taskDel.Status + "/" + $boardSessDel.Status)

    $memList = Invoke-Api -Path "/api/memory?scope=long_term"
    Check "memory endpoint reachable" ($memList.Status -eq 200 -and $null -ne $memList.Json.entries) ("status=" + $memList.Status)
    $usageList = Invoke-Api -Path "/api/usage"
    Check "usage endpoint reachable" ($usageList.Status -eq 200 -and $null -ne $usageList.Json.rows) ("status=" + $usageList.Status)

    # CLI 日志命令：wind-chalk logs --lines N 可查看日志尾部
    $logCli = & $exe logs --home $homeDir --lines 5 2>$null
    $logCliText = ($logCli -join "`n")
    Check "cli logs command prints tail" ($LASTEXITCODE -eq 0 -and $logCliText.Trim().Length -gt 0) ("exit=" + $LASTEXITCODE)

    $cliDeleted = Invoke-Api -Method DELETE -Path "/api/cli-tools/smoke-echo?scope=global" -Headers $csrfHeaders
    Check "cli-tool deleted" ($cliDeleted.Status -eq 200 -and $cliDeleted.Json.deleted -eq $true) ("status=" + $cliDeleted.Status)

    $mcp = Invoke-Api -Path "/api/mcp-servers"
    Check "mcp-servers endpoint reachable (not started)" ($mcp.Status -eq 200 -and $null -ne $mcp.Json.servers -and $mcp.Json.started -eq $false) ("status=" + $mcp.Status)

    $mcpProbe = Invoke-Api -Path "/api/mcp-servers?probe=true"
    Check "mcp probe reachable (probed=true)" ($mcpProbe.Status -eq 200 -and $mcpProbe.Json.probed -eq $true -and $null -ne $mcpProbe.Json.servers) ("status=" + $mcpProbe.Status)

    # 通知渠道：列表 / 校验 / 建-改-删 / 投递记录
    $null = Invoke-Api -Method PUT -Path "/api/settings" -Headers $csrfHeaders -Body @{ patch = @{ "notify.allow_private_urls" = $true } }
    $notifyList = Invoke-Api -Path "/api/notify/channels"
    Check "notify channels endpoint reachable" ($notifyList.Status -eq 200 -and $null -ne $notifyList.Json.channels -and $notifyList.Json.events.Count -ge 6) ("status=" + $notifyList.Status)
    $notifyBad = Invoke-Api -Method POST -Path "/api/notify/channels" -Headers $csrfHeaders -Body @{ name = "bad"; kind = "sms"; url = "https://example.com" }
    Check "notify channel invalid kind rejected" ($notifyBad.Status -eq 400) ("status=" + $notifyBad.Status)
    $notifyCreated = Invoke-Api -Method POST -Path "/api/notify/channels" -Headers $csrfHeaders -Body @{ name = "smoke-hook"; kind = "webhook"; url = "http://127.0.0.1:1/hook"; events = @("run.failed"); enabled = $false }
    Check "notify channel created" ($notifyCreated.Status -eq 201 -and $notifyCreated.Json.id -like "ntf_*" -and $notifyCreated.Json.has_secret -eq $false) ("status=" + $notifyCreated.Status + " body=" + $notifyCreated.Text)
    $notifyId = $notifyCreated.Json.id
    $notifyPatched = Invoke-Api -Method PATCH -Path "/api/notify/channels/$notifyId" -Headers $csrfHeaders -Body @{ enabled = $true }
    Check "notify channel patched" ($notifyPatched.Status -eq 200 -and $notifyPatched.Json.enabled -eq $true) ("status=" + $notifyPatched.Status)
    $notifyDeleted = Invoke-Api -Method DELETE -Path "/api/notify/channels/$notifyId" -Headers $csrfHeaders
    Check "notify channel deleted" ($notifyDeleted.Status -eq 200 -and $notifyDeleted.Json.deleted -eq $true) ("status=" + $notifyDeleted.Status)
    $notifyDeliveries = Invoke-Api -Path "/api/notify/deliveries"
    Check "notify deliveries endpoint reachable" ($notifyDeliveries.Status -eq 200 -and $null -ne $notifyDeliveries.Json.deliveries) ("status=" + $notifyDeliveries.Status)

    # 自定义工具（HTTP / 脚本）：列表 / 保存 / 出现在工具页 / 删除
    $customList = Invoke-Api -Path "/api/custom-tools"
    Check "custom-tools endpoint reachable" ($customList.Status -eq 200 -and $null -ne $customList.Json.tools) ("status=" + $customList.Status)
    $customSaved = Invoke-Api -Method POST -Path "/api/custom-tools" -Headers $csrfHeaders -Body @{ name = "smoke-http"; kind = "http"; method = "GET"; url = "https://example.com/api?q={{q}}"; risk = "low" }
    Check "custom http tool saved" ($customSaved.Status -eq 201 -and $customSaved.Json.saved -eq $true) ("status=" + $customSaved.Status + " body=" + $customSaved.Text)
    $toolsPage = Invoke-Api -Path "/api/tools"
    $smokeCustom = $toolsPage.Json.custom_tools | Where-Object { $_.name -eq "smoke-http" }
    Check "custom tool listed on tools page" ($toolsPage.Status -eq 200 -and $null -ne $smokeCustom -and $smokeCustom.registered -eq $true) ("status=" + $toolsPage.Status)
    $customDeleted = Invoke-Api -Method DELETE -Path "/api/custom-tools/smoke-http?scope=global" -Headers $csrfHeaders
    Check "custom tool deleted" ($customDeleted.Status -eq 200 -and $customDeleted.Json.deleted -eq $true) ("status=" + $customDeleted.Status)

    # 模型记录（审计）：列表 / 清空
    $llmRecords = Invoke-Api -Path "/api/llm-records"
    Check "llm-records endpoint reachable" ($llmRecords.Status -eq 200 -and $null -ne $llmRecords.Json.records) ("status=" + $llmRecords.Status)

    $channelSearch = Invoke-Api -Path "/api/channel/search?q=smoke"
    Check "channel search reachable" ($channelSearch.Status -eq 200 -and $null -ne $channelSearch.Json.messages) ("status=" + $channelSearch.Status)

    $logFile = Join-Path $homeDir "logs\wind-chalk.log"
    Check "log file written" (Test-Path $logFile)

    # 内嵌前端（M7）：把 --web-dir 指到不存在的目录，静态页仍能从二进制里读出来
    $embeddedHome = Join-Path $homeDir "embedded-home"
    $portEmbedded = if ($Port -lt 39980) { $Port + 3 } else { $Port - 3 }
    $serverEmbedded = Start-Process -FilePath $exe -ArgumentList @("serve", "--port", "$portEmbedded", "--home", $embeddedHome, "--web-dir", (Join-Path $embeddedHome "no-such-web")) -PassThru -WindowStyle Hidden
    try {
        $readyEmbedded = $false
        for ($i = 0; $i -lt 60; $i++) {
            try {
                $r = Invoke-WebRequest -Uri "http://127.0.0.1:$portEmbedded/api/health" -UseBasicParsing -TimeoutSec 2
                if ($r.StatusCode -eq 200) { $readyEmbedded = $true; break }
            } catch { }
            Start-Sleep -Milliseconds 150
        }
        Check "embedded-web server ready" $readyEmbedded
        $index = Invoke-WebRequest -Uri "http://127.0.0.1:$portEmbedded/" -UseBasicParsing -TimeoutSec 5
        Check "embedded index.html served without web dir" ($index.StatusCode -eq 200 -and $index.Content -match "wind-chalk" -and $index.Content -match "main\.js") ("status=" + $index.StatusCode)
        $mainJs = Invoke-WebRequest -Uri "http://127.0.0.1:$portEmbedded/js/main.js" -UseBasicParsing -TimeoutSec 5
        Check "embedded asset js/main.js served" ($mainJs.StatusCode -eq 200 -and $mainJs.Content.Length -gt 200) ("status=" + $mainJs.StatusCode)
    } finally {
        if ($serverEmbedded -and -not $serverEmbedded.HasExited) {
            Stop-Process -Id $serverEmbedded.Id -Force
        }
    }
} finally {
    if ($server -and -not $server.HasExited) {
        Stop-Process -Id $server.Id -Force
    }
    if (-not $KeepTemp) {
        Start-Sleep -Milliseconds 300
        Remove-Item -Recurse -Force $homeDir -ErrorAction SilentlyContinue
    } else {
        Write-Host "保留临时 home: $homeDir"
    }
}

if ($failures.Count -gt 0) {
    Write-Host ""
    Write-Host "冒烟失败项: $($failures -join ', ')" -ForegroundColor Red
    exit 1
}

# ---------------- 第二阶段：非回环 0.0.0.0 → setup / 登录（M7）----------------
$port2 = if ($Port -lt 39990) { $Port + 1 } else { $Port - 1 }
$home2 = Join-Path ([System.IO.Path]::GetTempPath()) ("wc-smoke-auth-" + [Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $home2 | Out-Null
$config = @{ server = @{ allowed_hosts = @("127.0.0.1:$port2") } } | ConvertTo-Json -Depth 5
# 不要 BOM：Windows PowerShell 5.1 的 Set-Content -Encoding UTF8 会带 BOM，JSON 解析会失败
[System.IO.File]::WriteAllText((Join-Path $home2 "config.json"), $config, (New-Object System.Text.UTF8Encoding($false)))
$base = "http://127.0.0.1:$port2"
$server2 = Start-Process -FilePath $exe -ArgumentList @("serve", "--addr", "0.0.0.0:$port2", "--home", $home2, "--web-dir", (Join-Path $root "web")) -PassThru -WindowStyle Hidden
try {
    $ready2 = $false
    for ($i = 0; $i -lt 60; $i++) {
        try {
            $r = Invoke-WebRequest -Uri "$base/api/health" -UseBasicParsing -TimeoutSec 2
            if ($r.StatusCode -eq 200) { $ready2 = $true; break }
        } catch { }
        Start-Sleep -Milliseconds 150
    }
    Check "0.0.0.0 server ready" $ready2

    $denied = Invoke-Api -Path "/api/sessions"
    Check "auth mode: sessions requires login (401)" ($denied.Status -eq 401 -and $denied.Json.error.code -eq "E_UNAUTHORIZED") ("status=" + $denied.Status)

    $me2 = Invoke-Api -Path "/api/auth/me"
    Check "auth mode: me reports needs_setup" ($me2.Status -eq 200 -and $me2.Json.auth_required -eq $true -and $me2.Json.needs_setup -eq $true -and $me2.Json.authenticated -eq $false) ("status=" + $me2.Status + " body=" + $me2.Text)
    $csrf2 = $me2.Json.csrfToken
    $headers2 = @{ "X-WC-CSRF" = $csrf2 }

    $tokenFile = Join-Path $home2 "keys\setup-token.txt"
    $setupToken = if (Test-Path $tokenFile) { (Get-Content -Raw $tokenFile).Trim() } else { "" }
    Check "setup token file generated" ($setupToken.Length -ge 16)

    $badSetup = Invoke-Api -Method POST -Path "/api/setup" -Headers $headers2 -Body @{ username = "admin"; password = "correct-horse-1"; setup_token = "wrong-token" }
    Check "setup with wrong token is 401" ($badSetup.Status -eq 401 -and $badSetup.Json.error.code -eq "E_BAD_CREDENTIALS") ("status=" + $badSetup.Status)

    $sess = $null
    $setupBody = @{ username = "admin"; password = "correct-horse-1"; setup_token = $setupToken } | ConvertTo-Json -Compress
    $setupResp = Invoke-WebRequest -Method POST -Uri "$base/api/setup" -Headers $headers2 -ContentType "application/json" -Body $setupBody -SessionVariable sess -UseBasicParsing -TimeoutSec 15
    Check "setup creates admin and sets session cookie" ($setupResp.StatusCode -eq 201 -and $null -ne $sess.Cookies.GetCookies($base)["wc_session"]) ("status=" + $setupResp.StatusCode)

    $sessionsResp = Invoke-WebRequest -Uri "$base/api/sessions" -WebSession $sess -UseBasicParsing -TimeoutSec 15
    Check "session cookie grants access" ($sessionsResp.StatusCode -eq 200) ("status=" + $sessionsResp.StatusCode)

    $logoutResp = Invoke-WebRequest -Method POST -Uri "$base/api/auth/logout" -Headers $headers2 -ContentType "application/json" -Body "{}" -WebSession $sess -UseBasicParsing -TimeoutSec 15
    Check "logout succeeds" ($logoutResp.StatusCode -eq 200) ("status=" + $logoutResp.StatusCode)

    $afterLogout = Invoke-Api -Path "/api/sessions" -Headers @{ "Cookie" = "wc_session=invalid-after-logout" }
    Check "bogus cookie is rejected (401)" ($afterLogout.Status -eq 401) ("status=" + $afterLogout.Status)

    $badLogin = Invoke-Api -Method POST -Path "/api/auth/login" -Headers $headers2 -Body @{ username = "admin"; password = "wrong-password-1" }
    Check "login with wrong password is 401" ($badLogin.Status -eq 401 -and $badLogin.Json.error.code -eq "E_BAD_CREDENTIALS") ("status=" + $badLogin.Status)

    $sess2 = $null
    $loginBody = @{ username = "admin"; password = "correct-horse-1" } | ConvertTo-Json -Compress
    $loginResp = Invoke-WebRequest -Method POST -Uri "$base/api/auth/login" -Headers $headers2 -ContentType "application/json" -Body $loginBody -SessionVariable sess2 -UseBasicParsing -TimeoutSec 15
    Check "login with password succeeds" ($loginResp.StatusCode -eq 200) ("status=" + $loginResp.StatusCode)

    $meLoggedIn = Invoke-WebRequest -Uri "$base/api/auth/me" -WebSession $sess2 -UseBasicParsing -TimeoutSec 15
    $meJson = $meLoggedIn.Content | ConvertFrom-Json
    Check "me after login reports authenticated admin" ($meJson.authenticated -eq $true -and $meJson.user.name -eq "admin") ("body=" + $meLoggedIn.Content)
} finally {
    if ($server2 -and -not $server2.HasExited) {
        Stop-Process -Id $server2.Id -Force
    }
    if (-not $KeepTemp) {
        Start-Sleep -Milliseconds 300
        Remove-Item -Recurse -Force $home2 -ErrorAction SilentlyContinue
    } else {
        Write-Host "保留临时 home: $home2"
    }
}

if ($failures.Count -gt 0) {
    Write-Host ""
    Write-Host "冒烟失败项: $($failures -join ', ')" -ForegroundColor Red
    exit 1
}
Write-Host ""
Write-Host "冒烟全部通过 (port=$Port)" -ForegroundColor Green
exit 0
