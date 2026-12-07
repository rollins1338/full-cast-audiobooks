# Render one chapter of one book on this PC for dual_render.py.
#
#   powershell -NoProfile -ExecutionPolicy Bypass -File C:\fullcast\app\run_chapter.ps1 <Book> <Chapter> [MaxChars] [Retries]
#
# Touches nothing outside C:\fullcast. Stops a stale renderer left by an earlier
# run (only processes whose command line is C:\fullcast\app\render_engine.py),
# runs the chapter at High priority (never Realtime), streams its output and
# exits with its exit code.
param(
    [Parameter(Mandatory = $true)][string]$Book,
    [Parameter(Mandatory = $true)][int]$Chapter,
    [int]$MaxChars = 200,
    [int]$Retries = 2
)

$ErrorActionPreference = 'Continue'

$env:PATH = 'C:\fullcast\ffmpeg\bin;' + $env:PATH
$env:COQUI_TOS_AGREED = '1'
$env:PYTHONUNBUFFERED = '1'
$env:PYTHONUTF8 = '1'
$env:PYTHONIOENCODING = 'utf-8'

$python = 'C:\fullcast\.venv\Scripts\python.exe'
$engine = 'C:\fullcast\app\render_engine.py'
$plan = "C:\fullcast\books\$Book\plan_win.json"
$chunkOut = 'C:\fullcast\out\{0}\ch{1:d3}' -f $Book, $Chapter

if (-not (Test-Path $python)) { [Console]::Error.WriteLine("missing $python"); exit 3 }
if (-not (Test-Path $engine)) { [Console]::Error.WriteLine("missing $engine"); exit 3 }
if (-not (Test-Path $plan)) { [Console]::Error.WriteLine("missing $plan"); exit 3 }

# A renderer from an earlier, interrupted run would compete for the same chunks.
try {
    Get-CimInstance Win32_Process -Filter "Name = 'python.exe'" -ErrorAction Stop |
        Where-Object { $_.CommandLine -and $_.CommandLine.Contains('C:\fullcast\app\render_engine.py') } |
        ForEach-Object {
            try { Stop-Process -Id $_.ProcessId -Force -ErrorAction Stop } catch { }
        }
} catch { }

$psi = New-Object System.Diagnostics.ProcessStartInfo
$psi.FileName = $python
$psi.Arguments = '"{0}" --chapters {1} --no-blend --plain --max-chars {2} --retries {3} --out "{4}"' -f `
    $engine, $Chapter, $MaxChars, $Retries, $chunkOut
$psi.WorkingDirectory = 'C:\fullcast'
$psi.UseShellExecute = $false
$psi.RedirectStandardOutput = $true
$psi.RedirectStandardError = $true
$psi.CreateNoWindow = $true

$proc = New-Object System.Diagnostics.Process
$proc.StartInfo = $psi
[void]$proc.Start()

# High, not Realtime: this must never starve the machine it is running on.
try { $proc.PriorityClass = [System.Diagnostics.ProcessPriorityClass]::High } catch { }

$outEvent = { param($sender, $e) if ($null -ne $e.Data) { [Console]::Out.WriteLine($e.Data) } }
$errEvent = { param($sender, $e) if ($null -ne $e.Data) { [Console]::Error.WriteLine($e.Data) } }
$proc.add_OutputDataReceived($outEvent)
$proc.add_ErrorDataReceived($errEvent)
$proc.BeginOutputReadLine()
$proc.BeginErrorReadLine()
$proc.WaitForExit()

exit $proc.ExitCode
