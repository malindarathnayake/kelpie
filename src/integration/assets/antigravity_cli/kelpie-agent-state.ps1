# installed by kelpie
# managed by kelpie; reinstalling or updating the integration overwrites this file.
# add custom hooks beside this file instead of editing it.
# KELPIE_INTEGRATION_ID=antigravity_cli
# KELPIE_INTEGRATION_VERSION=6

# Reports the Antigravity conversation so Kelpie can resume the pane, and a hash
# of the prompt so Kelpie can confirm supervisor prompts. Lifecycle state comes
# from Kelpie's screen detection.
#   invocation (PreInvocation): session report, then the prompt report; kelpie
#     reports only the first model call of each turn.
#   stop (Stop): ends the turn so an identical next prompt is reported again.

param([string]$Action = "")

# Antigravity CLI expects a JSON object on stdout and this hook never injects
# anything, so every exit path emits an empty object.
function Exit-Hook {
    Write-Output "{}"
    exit 0
}

if ($Action -ne "session" -and $Action -ne "invocation" -and $Action -ne "stop") { Exit-Hook }
if ($env:KELPIE_ENV -ne "1") { Exit-Hook }
if ([string]::IsNullOrWhiteSpace($env:KELPIE_PANE_ID)) { Exit-Hook }

$kelpie = if ([string]::IsNullOrWhiteSpace($env:KELPIE_BIN_PATH)) { "kelpie" } else { $env:KELPIE_BIN_PATH }

# Read hook input as raw bytes: the prompt report forwards them unchanged, and the
# session report decodes them as UTF-8 even when the console input code page is
# not UTF-8 (for example CP949 on Korean Windows).
$buffer = New-Object System.IO.MemoryStream
try {
    [Console]::OpenStandardInput().CopyTo($buffer)
} catch {
    Exit-Hook
}

function Quote-NativeArgument([string]$Value) {
    $escaped = [regex]::Replace($Value, '(\\*)"', '${1}${1}\"')
    $escaped = [regex]::Replace($escaped, '(\\+)\z', '${1}${1}')
    return '"' + $escaped + '"'
}

# One deadline bounds every kelpie child of this hook run (agy waits 10 s for the
# hook), so a stalled server cannot hold the hook open.
$hookClock = [System.Diagnostics.Stopwatch]::StartNew()
$hookBudgetMs = 6000

# Runs kelpie with $Arguments, optionally forwarding the hook JSON on stdin, and
# kills it when the hook deadline passes.
function Invoke-BoundedKelpie([string]$Arguments, [bool]$ForwardInput) {
    $process = $null
    try {
        $startInfo = New-Object System.Diagnostics.ProcessStartInfo
        $startInfo.FileName = $kelpie
        $startInfo.Arguments = $Arguments
        $startInfo.UseShellExecute = $false
        $startInfo.CreateNoWindow = $true
        $startInfo.RedirectStandardInput = $true
        $startInfo.RedirectStandardOutput = $true
        $startInfo.RedirectStandardError = $true
        $process = [System.Diagnostics.Process]::Start($startInfo)
        $forwarded = $true
        if ($ForwardInput) {
            $buffer.Position = 0
            $forwarding = $buffer.CopyToAsync($process.StandardInput.BaseStream)
            $remaining = [Math]::Max(0, $hookBudgetMs - [int]$hookClock.ElapsedMilliseconds)
            $forwarded = $forwarding.Wait($remaining)
        }
        if ($forwarded) {
            $process.StandardInput.Close()
            $remaining = [Math]::Max(0, $hookBudgetMs - [int]$hookClock.ElapsedMilliseconds)
            [void]$process.WaitForExit($remaining)
        }
    } catch {
    } finally {
        if ($null -ne $process) {
            try { if (-not $process.HasExited) { $process.Kill() } } catch {}
            try { $process.StandardInput.Close() } catch {}
            try { $process.Dispose() } catch {}
        }
    }
}

# kelpie reads the hook JSON and reports only a hash of the prompt.
function Invoke-PromptReport {
    $paneArgument = Quote-NativeArgument $env:KELPIE_PANE_ID
    Invoke-BoundedKelpie "pane report-prompt-submitted $paneArgument --source kelpie:antigravity_cli --agent agy" $true
}

if ($Action -eq "stop") {
    Invoke-PromptReport
    Exit-Hook
}

try {
    $inputText = [System.Text.Encoding]::UTF8.GetString($buffer.ToArray())
    if ($inputText.Length -gt 0 -and $inputText[0] -eq [char]0xFEFF) {
        $inputText = $inputText.Substring(1)
    }
    $payload = if ([string]::IsNullOrWhiteSpace($inputText)) { $null } else { $inputText | ConvertFrom-Json }
} catch {
    $payload = $null
}

$conversationId = if ($null -ne $payload -and $payload.conversationId -is [string]) { $payload.conversationId } else { $null }
if (-not [string]::IsNullOrWhiteSpace($conversationId)) {
    $seq = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
    $sessionArgs = @(
        "pane",
        "report-agent-session",
        (Quote-NativeArgument $env:KELPIE_PANE_ID),
        "--source",
        "kelpie:antigravity_cli",
        "--agent",
        "agy",
        "--seq",
        "$seq",
        "--agent-session-id",
        (Quote-NativeArgument $conversationId)
    )
    if ($payload.transcriptPath -is [string] -and -not [string]::IsNullOrWhiteSpace($payload.transcriptPath)) {
        $sessionArgs += @("--agent-session-path", (Quote-NativeArgument $payload.transcriptPath))
    }
    Invoke-BoundedKelpie ($sessionArgs -join " ") $false
}

if ($Action -eq "invocation") { Invoke-PromptReport }
Exit-Hook
