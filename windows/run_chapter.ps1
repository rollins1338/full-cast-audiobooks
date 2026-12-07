# Render one chapter of one book on this PC for dual_render.py.
#
#   powershell -NoProfile -ExecutionPolicy Bypass -File C:\fullcast\app\run_chapter.ps1 <Book> <Chapter> [MaxChars] [Retries]
#
# Touches nothing outside C:\fullcast. Stops a stale renderer left by an earlier
# run (only processes whose command line is C:\fullcast\app\render_engine.py),
# runs the chapter at High priority (never Realtime), streams its output and
# exits with its exit code.
#
# Everything is logged to C:\fullcast\out\<Book>\ch<NNN>\run.log, because over ssh
# nothing else survives to tell us why a run failed. The child's output goes to
# run.out.log / run.err.log and is tailed from there: no .NET event handlers, which
# need a runspace the threadpool threads do not have (that killed powershell.exe).
param(
    [Parameter(Mandatory = $true)][string]$Book,
    [Parameter(Mandatory = $true)][int]$Chapter,
    [int]$MaxChars = 200,
    [int]$Retries = 2
)

$ErrorActionPreference = 'Continue'
# The child writes UTF-8; without this the box-drawing of its progress banner is
# re-encoded to the OEM code page and the ssh stream carries invalid UTF-8.
try { [Console]::OutputEncoding = New-Object System.Text.UTF8Encoding($false) } catch { }

$python = 'C:\fullcast\.venv\Scripts\python.exe'
$engine = 'C:\fullcast\app\render_engine.py'
$plan = "C:\fullcast\books\$Book\plan_win.json"
$chunkOut = 'C:\fullcast\out\{0}\ch{1:d3}' -f $Book, $Chapter
$runLog = Join-Path $chunkOut 'run.log'
$outLog = Join-Path $chunkOut 'run.out.log'
$errLog = Join-Path $chunkOut 'run.err.log'
$Head = 'C:\fullcast'

# The log is the only witness of what happened on this machine: open it first.
try {
    $null = New-Item -ItemType Directory -Force -Path $chunkOut -ErrorAction Stop
} catch {
    [Console]::Error.WriteLine("cannot create $chunkOut : $($_.Exception.Message)")
    exit 4
}

function Log([string]$Text) {
    try { Add-Content -LiteralPath $runLog -Value $Text -Encoding UTF8 } catch { }
}

# How many lines of each file have already been shown. A hashtable, not [ref]: it is
# shared by reference and cannot be lost in parameter binding.
$script:seen = @{ out = 0; err = 0 }

# The child's redirection holds the file open for writing, so it has to be opened
# with FileShare.ReadWrite: [IO.File]::ReadAllText (FileShare.Read) gets a sharing
# violation and every line would silently arrive only after the child exits.
function Read-Text([string]$Path) {
    $fs = New-Object IO.FileStream($Path, [IO.FileMode]::Open, [IO.FileAccess]::Read,
        ([IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete))
    $sr = $null
    try {
        $sr = New-Object IO.StreamReader($fs, [Text.Encoding]::UTF8)
        return $sr.ReadToEnd()
    } finally {
        if ($sr) { $sr.Dispose() }
        $fs.Dispose()
    }
}

# Complete lines only: the child may be halfway through writing the last one.
function Read-Complete([string]$Path, [string]$Key, [bool]$Final = $false) {
    if (-not (Test-Path -LiteralPath $Path)) { return @() }
    try { $text = Read-Text $Path } catch {
        if (-not $script:seen.ContainsKey("$Key-read-error")) {
            $script:seen["$Key-read-error"] = 1
            Log ("cannot read {0}: {1}" -f $Path, $_.Exception.Message)
        }
        return @()
    }
    if (-not $text) { return @() }
    $parts = $text -split "`n"
    if ($Final) {
        $end = $parts.Count - 1
        while ($end -ge 0 -and $parts[$end].Trim() -eq '') { $end-- }
    } else {
        $end = $parts.Count - 2      # the last part is an unfinished line: hold it back
    }
    if ($end -lt 0) { return @() }
    $done = @($parts[0..$end] | ForEach-Object { $_.TrimEnd("`r") })
    if ($done.Count -le $script:seen[$Key]) { return @() }
    $new = @($done[$script:seen[$Key]..($done.Count - 1)])
    $script:seen[$Key] = $done.Count
    return $new
}

function Emit([string]$Path, [string]$Key, [bool]$IsError, [bool]$Final = $false) {
    foreach ($line in (Read-Complete $Path $Key $Final)) {
        if ($IsError) { [Console]::Error.WriteLine($line); [Console]::Error.Flush() }
        else { [Console]::Out.WriteLine($line); [Console]::Out.Flush() }
        Log $line
    }
}

try {
    Log ("=== {0} run_chapter.ps1" -f (Get-Date -Format 'yyyy-MM-dd HH:mm:ss'))
    Log ("book={0} chapter={1} max-chars={2} retries={3}" -f $Book, $Chapter, $MaxChars, $Retries)
    Log ("python={0}" -f $python)
    Log ("out={0}" -f $chunkOut)

    $env:PATH = 'C:\fullcast\ffmpeg\bin;' + $env:PATH
    $env:COQUI_TOS_AGREED = '1'
    $env:PYTHONUNBUFFERED = '1'
    $env:PYTHONUTF8 = '1'
    $env:PYTHONIOENCODING = 'utf-8'

    foreach ($missing in @(
            @{ Path = $python; What = 'python' },
            @{ Path = $engine; What = 'render_engine.py' },
            @{ Path = $plan; What = 'plan_win.json' })) {
        if (-not (Test-Path -LiteralPath $missing.Path)) {
            $msg = "missing $($missing.What): $($missing.Path)"
            Log $msg
            [Console]::Error.WriteLine($msg)
            exit 3
        }
    }

    # A renderer from an earlier, interrupted run would compete for the same chunks.
    try {
        $stale = @(Get-CimInstance Win32_Process -Filter "Name = 'python.exe'" -ErrorAction Stop |
            Where-Object { $_.CommandLine -and $_.CommandLine.Contains('C:\fullcast\app\render_engine.py') })
    } catch {
        $stale = @()
        Log ("stale-run check failed: {0}" -f $_.Exception.Message)
    }
    foreach ($p in $stale) {
        try {
            Stop-Process -Id $p.ProcessId -Force -ErrorAction Stop
            Log ("stopped stale renderer pid {0}" -f $p.ProcessId)
        } catch {
            Log ("could not stop stale renderer pid {0}: {1}" -f $p.ProcessId, $_.Exception.Message)
        }
    }

    $argList = @(
        '"' + $python + '"', '"' + $engine + '"', '"' + $plan + '"',
        '--chapters', $Chapter, '--no-blend', '--plain',
        '--max-chars', $MaxChars, '--retries', $Retries, '--out', '"' + $chunkOut + '"'
    )
    $inner = ($argList -join ' ') + ' > "' + $outLog + '" 2> "' + $errLog + '"'
    Log ("command: {0}" -f $inner)

    # cmd.exe runs it and does the redirection, so the child's stdin/stdout stay out of
    # PowerShell's hands. System.Diagnostics.Process (not Start-Process) is used because
    # only it reports the child's exit code: Start-Process -PassThru leaves ExitCode null.
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $env:ComSpec
    $psi.Arguments = '/d /s /c "' + $inner + '"'
    $psi.WorkingDirectory = $Head
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $started = Get-Date
    $proc = New-Object System.Diagnostics.Process
    $proc.StartInfo = $psi
    [void]$proc.Start()
    Log ("started pid {0}" -f $proc.Id)

    # High, not Realtime: this must never starve the machine it is running on.
    try { $proc.PriorityClass = [System.Diagnostics.ProcessPriorityClass]::High } catch {
        Log ("could not raise the priority: {0}" -f $_.Exception.Message)
    }

    while (-not $proc.HasExited) {
        Emit $outLog 'out' $false
        Emit $errLog 'err' $true
        Start-Sleep -Milliseconds 500
    }
    [void]$proc.WaitForExit()
    Start-Sleep -Milliseconds 200
    Emit $outLog 'out' $false $true
    Emit $errLog 'err' $true $true
    $code = $proc.ExitCode
    if ($null -eq $code) { $code = 1 }
    $secs = [int]((Get-Date) - $started).TotalSeconds
    Log ("=== exit {0} after {1}s" -f $code, $secs)
    exit $code
} catch {
    $msg = "run_chapter.ps1 failed: $($_.Exception.Message)"
    Log $msg
    Log $_.ScriptStackTrace
    [Console]::Error.WriteLine($msg)
    exit 4
}
