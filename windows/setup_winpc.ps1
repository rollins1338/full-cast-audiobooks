<#
    setup_winpc.ps1 - CPU or CUDA setup for the Full Cast Audiobooks XTTS-v2
    renderer, on any Windows 10/11 x64 PC.

    Used by two callers:
      * the first-run wizard, which runs `-Probe` to size up a PC and then runs
        the script for real while streaming its "[n/7] ..." step lines;
      * a human, who can just run it plainly.

    What it creates: C:\fullcast\{app,voices,books,out,downloads}, a Python
    3.10-3.12 venv in C:\fullcast\.venv, torch(+torchaudio), coqui-tts, an
    FFmpeg shared build in C:\fullcast\ffmpeg, and the cached XTTS-v2 model.
    If the PC has no Python 3.10-3.12 it installs Python 3.11.9 for the current
    user only, inside C:\fullcast\python311 (no launcher, no PATH change).

    It changes nothing outside C:\fullcast: no setx, no PATH edit, no reboot,
    no power-plan / firewall / Defender change, no MSI/EXE install beyond that
    per-user Python, and no existing Python install is touched.

    Downloads, and nothing else: PyPI wheels, the PyTorch wheel index, one
    python.org installer (only when needed), one BtbN shared FFmpeg zip, and
    the coqui XTTS-v2 checkpoint from Hugging Face.

    It loads the model once to cache it and never synthesises anything.

    Usage:
        powershell -NoProfile -ExecutionPolicy Bypass -File C:\fullcast\setup_winpc.ps1 [-Probe] [-Cuda] [-CudaIndex cu126] [-SkipModel] [-DryRun] [-ShowOutput]

    -Probe       print one JSON line describing the PC and exit 0. Installs
                 nothing, creates nothing.
    -Cuda        install the CUDA build of the same torch version instead of
                 the CPU build. Default index: cu126, else cu128, else cu130
                 (each one checked against the wheel index before use).
    -CudaIndex   force a specific CUDA index, e.g. cu128 for a Blackwell card.
    -SkipModel   do everything except the ~1.8 GB model download.
    -DryRun      print what each step would do, change nothing.
    -ShowOutput  stream tool output (pip, curl, ffmpeg) instead of hiding it.

    Exit codes: 0 on success, 1 on any failure with a one-line "ERROR: ..." on
    stderr.

    Idempotent: every step checks its own result first and reports
    "      already done" when there is nothing to do.
#>
[CmdletBinding()]
param(
    [string]$Root = 'C:\fullcast',
    [switch]$Probe,
    [switch]$Cuda,
    [string]$CudaIndex = '',
    [switch]$SkipModel,
    [switch]$DryRun,
    [switch]$ShowOutput
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

# --------------------------------------------------------------------------
# Targets
# --------------------------------------------------------------------------
$Venv        = Join-Path $Root '.venv'
$VenvPy      = Join-Path $Venv 'Scripts\python.exe'
$FfmpegRoot  = Join-Path $Root 'ffmpeg'
$FfmpegBin   = Join-Path $FfmpegRoot 'bin'
$FfmpegExe   = Join-Path $FfmpegBin 'ffmpeg.exe'
$FfmpegProbe = Join-Path $FfmpegBin 'ffprobe.exe'
$FfmpegUrl   = 'https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/latest/ffmpeg-n8.1-latest-win64-gpl-shared-8.1.zip'

$CpuIndexUrl = 'https://download.pytorch.org/whl/cpu'
# cu126 first: it is the newest CUDA line that still has torch, torchaudio AND
# torchcodec builds for cp311 win_amd64, and CUDA 12.x minor-version
# compatibility means it runs on any 12.x driver. cu128 has no torchcodec build
# (pip would take torchcodec from PyPI, which still works) and is what a
# Blackwell / RTX 50-series PC wants; cu130 needs a 580+ driver.
$CudaIndexPreference = @('cu126', 'cu128', 'cu130')

# Python runtimes this pipeline supports. 3.11 first: that is what
# coqui-tts 0.27.5 is tested against here; 3.10 is not supported by some
# coqui-tts extras, so it comes last.
$SupportedPythonMinors = @('3.11', '3.12', '3.10')
$PyInstallDir    = Join-Path $Root 'python311'
$PyInstallerUrl  = 'https://www.python.org/ftp/python/3.11.9/python-3.11.9-amd64.exe'
$PyInstallerFile = Join-Path $Root 'downloads\python-3.11.9-amd64.exe'
$PyInstallerArgs = @(
    '/quiet',
    'InstallAllUsers=0',
    "TargetDir=$PyInstallDir",
    'Include_launcher=0',
    'PrependPath=0',
    'Shortcuts=0',
    'AssociateFiles=0',
    'Include_test=0'
)

$CoquiTts     = '0.27.5'
$Transformers = '4.57.6'
$XttsModel    = 'tts_models/multilingual/multi-dataset/xtts_v2'

# torch/torchaudio pairs, tried in order. torch 2.15.0 has a cp311 win_amd64
# wheel but torchaudio has never been built at 2.15.0, so the first pair is
# rejected by pip and the second (newest matched pair coqui-tts accepts:
# torch>=2.2, torchaudio>=2.2.0) is what actually gets installed.
$TorchPairs = @(
    [pscustomobject]@{ Torch = '2.15.0'; TorchAudio = '2.15.0' },
    [pscustomobject]@{ Torch = '2.11.0'; TorchAudio = '2.11.0' }
)

$script:Failures = @()
$script:PySeq = 0
$script:CreatedTmp = $false
$script:CurlExe = $null
$script:TorchIndexUrl = $CpuIndexUrl

# --------------------------------------------------------------------------
# Output helpers
#
# Two lines per step, so a wizard can stream them:
#     [3/7] torch + torchaudio
#           done            (or "already done")
# Anything else (tool output) is suppressed unless -ShowOutput or a failure.
# --------------------------------------------------------------------------
function Say {
    param([string]$Text)
    Write-Host $Text
}

function StepStart {
    param([int]$Number, [string]$What)
    Say "[$Number/7] $What"
}

function StepDone { Say '      done' }
function StepAlready { Say '      already done' }
function StepWould {
    param([string]$What)
    Say "      would do: $What"
}

function Show-Tail {
    param([string[]]$Lines, [int]$Count = 15)
    $tail = @($Lines | Where-Object { "$_" -ne '' } | Select-Object -Last $Count)
    if ($tail.Count -eq 0) { return }
    Say '      tool output (last lines):'
    foreach ($l in $tail) { Say "        $l" }
}

# Close a step: "      done" when this run changed something, "      already
# done" when there was nothing to do, and under -DryRun one "      would do:"
# line per planned action (or "already done" when nothing was planned).
function Finish-Step {
    param([bool]$Changed = $false, [string[]]$WouldDo = @())
    if ($DryRun) {
        if ($WouldDo -and $WouldDo.Count -gt 0) {
            foreach ($w in $WouldDo) { StepWould $w }
        }
        else { StepAlready }
        return
    }
    if ($Changed) { StepDone } else { StepAlready }
}

# --------------------------------------------------------------------------
# Process helpers
# --------------------------------------------------------------------------

# Run a native command with its output captured (stdout+stderr) and returned as
# strings.  Exit code lands in $script:NativeExit.
#
# The local $ErrorActionPreference = 'Continue' matters: in PowerShell 5.1,
# redirecting a native command's stderr (2>&1) while the global preference is
# 'Stop' turns ordinary stderr output (a python traceback, a pip notice) into a
# terminating NativeCommandError.  Callers decide what to do with the exit code.
function Invoke-NativeCapture {
    param(
        [Parameter(Mandatory = $true)][string]$Exe,
        [string[]]$Arguments = @()
    )
    $ErrorActionPreference = 'Continue'
    $out = & $Exe @Arguments 2>&1
    $script:NativeExit = $LASTEXITCODE
    if ($null -eq $script:NativeExit) { $script:NativeExit = 0 }
    return @($out | ForEach-Object { "$_" })
}

# Run a tool for a step: stream output when asked, otherwise capture it and
# print the tail only when it fails.  Throws a one-line reason on failure.
function Invoke-Tool {
    param(
        [Parameter(Mandatory = $true)][string]$Exe,
        [string[]]$Arguments = @(),
        [string]$What = ''
    )
    if (-not $What) { $What = "$Exe $($Arguments -join ' ')" }
    if ($ShowOutput) {
        $ErrorActionPreference = 'Continue'
        & $Exe @Arguments
        $script:NativeExit = $LASTEXITCODE
        if ($null -eq $script:NativeExit) { $script:NativeExit = 0 }
        if ($script:NativeExit -ne 0) {
            throw "$What failed (exit code $script:NativeExit)"
        }
        return
    }
    $out = Invoke-NativeCapture -Exe $Exe -Arguments $Arguments
    if ($script:NativeExit -ne 0) {
        Show-Tail -Lines $out
        throw "$What failed (exit code $script:NativeExit)"
    }
}

# Run python code from a file under C:\fullcast\tmp and return its output.
#
# The code goes through a file rather than `python -c` because PowerShell 5.1
# strips embedded double quotes out of native arguments, which quietly mangles
# any code containing a string literal.
function Invoke-PyCode {
    param([Parameter(Mandatory = $true)][string]$Code)
    $tmpDir = Join-Path $Root 'tmp'
    if (-not (Test-Path $tmpDir)) {
        New-Item -ItemType Directory -Path $tmpDir -Force | Out-Null
        $script:CreatedTmp = $true
    }
    $script:PySeq = 1 + $script:PySeq
    $file = Join-Path $tmpDir "_py$($script:PySeq).py"
    Set-Content -Path $file -Value $Code -Encoding ASCII
    try {
        return (Invoke-NativeCapture -Exe $VenvPy -Arguments @($file))
    }
    finally {
        if (Test-Path $file) { Remove-Item $file -Force }
    }
}

# Run code on a specific python (not necessarily the venv), same file trick.
function Invoke-PyCodeWith {
    param(
        [Parameter(Mandatory = $true)][string]$PythonExe,
        [Parameter(Mandatory = $true)][string]$Code
    )
    $tmpDir = Join-Path $env:TEMP ('fullcast-pysnippet-' + [guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $tmpDir -Force | Out-Null
    $file = Join-Path $tmpDir 'snippet.py'
    Set-Content -Path $file -Value $Code -Encoding ASCII
    try {
        return (Invoke-NativeCapture -Exe $PythonExe -Arguments @($file))
    }
    finally {
        if (Test-Path $tmpDir) { Remove-Item $tmpDir -Recurse -Force -ErrorAction SilentlyContinue }
    }
}

# Print a python expression's stdout, or return $null when python fails.
function Get-PyOutput {
    param([string]$Code)
    $out = Invoke-PyCode -Code $Code
    if ($script:NativeExit -ne 0) { return $null }
    return (($out -join "`n").Trim())
}

function Assert-InRoot {
    param([string]$Path)
    $norm = [System.IO.Path]::GetFullPath($Path)
    $root = [System.IO.Path]::GetFullPath($Root).TrimEnd('\')
    if (-not $norm.StartsWith($root, [System.StringComparison]::OrdinalIgnoreCase)) {
        throw "refusing to touch $norm (outside $root)"
    }
}

function Get-UrlText {
    param([string]$Url)
    if ($script:CurlExe) {
        $out = Invoke-NativeCapture -Exe $script:CurlExe -Arguments @('-sL', '--max-time', '40', $Url)
        if ($script:NativeExit -ne 0) { return '' }
        return ($out -join "`n")
    }
    try {
        return (Invoke-WebRequest -Uri $Url -UseBasicParsing -TimeoutSec 40).Content
    }
    catch {
        return ''
    }
}

function Get-File {
    param([string]$Url, [string]$OutFile)
    Assert-InRoot $OutFile
    $parent = Split-Path -Parent $OutFile
    if (-not (Test-Path $parent)) { New-Item -ItemType Directory -Path $parent -Force | Out-Null }
    if (Test-Path $OutFile) { Remove-Item $OutFile -Force }
    if ($script:CurlExe) {
        Invoke-Tool -Exe $script:CurlExe -What "download $Url" -Arguments @(
            '-L', '--fail', '--retry', '3', '--retry-delay', '5', '--silent', '--show-error',
            '-o', $OutFile, $Url)
    }
    else {
        Invoke-WebRequest -Uri $Url -OutFile $OutFile -UseBasicParsing
    }
    if (-not (Test-Path $OutFile)) { throw "download produced no file: $Url" }
    if ((Get-Item $OutFile).Length -le 0) { throw "download is empty: $Url" }
}

# --------------------------------------------------------------------------
# Python discovery (3.10-3.12, 64-bit, verified by running it)
# --------------------------------------------------------------------------

function Get-PythonInfo {
    param([string]$Path)
    if (-not $Path) { return $null }
    if (-not (Test-Path $Path)) { return $null }
    # No quotes in this snippet on purpose - see Invoke-PyCode's comment.
    $code = 'import sys,platform;print(str(sys.version_info[0])+chr(46)+str(sys.version_info[1])+chr(32)+platform.machine())'
    $out = Invoke-NativeCapture -Exe $Path -Arguments @('-c', $code)
    if ($script:NativeExit -ne 0) { return $null }
    $line = @($out | Where-Object { "$_".Trim() } | Select-Object -First 1)
    if ($line.Count -eq 0) { return $null }
    $parts = @("$($line[0])".Trim() -split '\s+')
    if ($parts.Count -lt 2) { return $null }
    if ($parts[1] -ne 'AMD64') { return $null }
    if ($SupportedPythonMinors -notcontains $parts[0]) { return $null }
    return [pscustomobject]@{ Path = $Path; Version = $parts[0] }
}

# Returns @{ Path; Version } for the best usable Python 3.10-3.12, or $null.
# Order: `py -0p` entries first, then a Python this script installed earlier at
# C:\fullcast\python311.  Minor versions are tried in $SupportedPythonMinors
# order (3.11, 3.12, 3.10).
function Get-UsablePython {
    $byMinor = @{}

    $pyExe = $null
    $cmd = Get-Command py.exe -ErrorAction SilentlyContinue
    if ($cmd) { $pyExe = $cmd.Source }
    if (-not $pyExe) {
        $cand = Join-Path $env:SystemRoot 'py.exe'
        if (Test-Path $cand) { $pyExe = $cand }
    }
    if ($pyExe) {
        $listing = Invoke-NativeCapture -Exe $pyExe -Arguments @('-0p')
        foreach ($line in $listing) {
            if ("$line" -notmatch '-V:(\d+)\.(\d+)') { continue }
            $minor = "$($Matches[1]).$($Matches[2])"
            if ($SupportedPythonMinors -notcontains $minor) { continue }
            # The path may contain spaces ("C:\Program Files\Python311\..."),
            # so match up to the end of the line instead of to the next space.
            $m = [regex]::Match("$line", '([A-Za-z]:\\.*\.exe)\s*$')
            if (-not $m.Success) { continue }
            if (-not $byMinor.ContainsKey($minor)) { $byMinor[$minor] = $m.Groups[1].Value }
        }
    }

    $selfInstalled = Join-Path $PyInstallDir 'python.exe'
    if ((Test-Path $selfInstalled) -and -not $byMinor.ContainsKey('3.11')) {
        $byMinor['3.11'] = $selfInstalled
    }

    foreach ($minor in $SupportedPythonMinors) {
        if (-not $byMinor.ContainsKey($minor)) { continue }
        $info = Get-PythonInfo -Path $byMinor[$minor]
        if ($info) { return $info }
    }
    return $null
}

# --------------------------------------------------------------------------
# CUDA wheel-index discovery
# --------------------------------------------------------------------------

function Test-IndexPair {
    param([string]$IndexName, [string]$TorchVer, [string]$AudioVer)
    $base = "https://download.pytorch.org/whl/$IndexName"
    $tv = [regex]::Escape($TorchVer)
    $av = [regex]::Escape($AudioVer)
    $tHtml = Get-UrlText "$base/torch/"
    if (-not $tHtml) { return $false }
    if ($tHtml -notmatch "torch-$tv(%2B|\+)[A-Za-z0-9.]+-cp311-cp311-win_amd64\.whl") { return $false }
    $aHtml = Get-UrlText "$base/torchaudio/"
    if (-not $aHtml) { return $false }
    if ($aHtml -notmatch "torchaudio-$av(%2B|\+)[A-Za-z0-9.]+-cp311-cp311-win_amd64\.whl") { return $false }
    return $true
}

function Resolve-CudaIndex {
    param([string]$TorchVer, [string]$AudioVer)
    $candidates = @()
    if ($CudaIndex) { $candidates = @($CudaIndex) } else { $candidates = $CudaIndexPreference }
    foreach ($idx in $candidates) {
        if (Test-IndexPair -IndexName $idx -TorchVer $TorchVer -AudioVer $AudioVer) { return $idx }
    }
    return $null
}

# --------------------------------------------------------------------------
# -Probe: one JSON line, installs nothing
# --------------------------------------------------------------------------
function Get-ProbeObject {
    $cpuName = $null
    $gpuName = $null
    $nvidia = $false
    $ramGb = 0
    $freeGb = 0

    try {
        $proc = @(Get-CimInstance -ClassName Win32_Processor -Property Name -ErrorAction Stop)
        if ($proc.Count -gt 0 -and $proc[0].Name) { $cpuName = "$($proc[0].Name)".Trim() }
    }
    catch { }

    try {
        $vc = @(Get-CimInstance -ClassName Win32_VideoController -Property Name, AdapterRAM -ErrorAction Stop)
        $nvidiaCards = @($vc | Where-Object { "$($_.Name)" -match 'NVIDIA' })
        if ($nvidiaCards.Count -gt 0) {
            $gpuName = "$($nvidiaCards[0].Name)".Trim()
            $nvidia = $true
        }
        else {
            $main = @($vc | Sort-Object -Property AdapterRAM -Descending) | Select-Object -First 1
            if ($main) { $gpuName = "$($main.Name)".Trim() }
        }
    }
    catch { }

    if (-not $nvidia) {
        $smi = Get-Command nvidia-smi.exe -ErrorAction SilentlyContinue
        if (-not $smi) {
            $candidate = Join-Path $env:SystemRoot 'System32\nvidia-smi.exe'
            if (Test-Path $candidate) { $nvidia = $true }
        }
        else { $nvidia = $true }
    }

    try {
        $cs = Get-CimInstance -ClassName Win32_ComputerSystem -Property TotalPhysicalMemory -ErrorAction Stop
        if ($cs.TotalPhysicalMemory) { $ramGb = [int][math]::Round($cs.TotalPhysicalMemory / 1GB) }
    }
    catch { }

    try {
        $freeGb = [int][math]::Round((Get-PSDrive -Name C).Free / 1GB)
    }
    catch { }

    $python = $null
    try {
        $py = Get-UsablePython
        if ($py) { $python = $py.Path }
    }
    catch { }

    return [ordered]@{
        cpu     = $cpuName
        gpu     = $gpuName
        nvidia  = [bool]$nvidia
        ram_gb  = [int]$ramGb
        free_gb = [int]$freeGb
        python  = $python
        setup   = [bool](Test-Path $VenvPy)
    }
}

if ($Probe) {
    try {
        $payload = Get-ProbeObject
        Write-Output (ConvertTo-Json -InputObject $payload -Compress)
        exit 0
    }
    catch {
        $reason = ("$($_.Exception.Message)" -replace '\s+', ' ').Trim()
        [Console]::Error.WriteLine("ERROR: probe failed: $reason")
        exit 1
    }
}

# --------------------------------------------------------------------------
# Pre-flight
# --------------------------------------------------------------------------
Say '=============================================================='
Say ' Full Cast Audiobooks - Windows setup (XTTS-v2)'
Say " root: $Root"
Say (" build: {0}" -f $(if ($Cuda) { 'CUDA' } else { 'CPU' }))
if ($DryRun) { Say ' mode: dry run (nothing will be changed)' }
Say '=============================================================='

$curlPath = Join-Path $env:SystemRoot 'System32\curl.exe'
if (Test-Path $curlPath) { $script:CurlExe = $curlPath }

# Quote-free python snippets: PowerShell 5.1 strips double quotes out of native
# arguments, so these go through -c with no string literals at all.
$snipPyMinor  = 'import sys;print(str(sys.version_info[0])+chr(46)+str(sys.version_info[1]))'
$snipTorchVer = 'import torch,torchaudio;print(torch.__version__+chr(32)+torchaudio.__version__)'
$snipTorchOne = 'import torch;print(torch.__version__)'

$exitCode = 0
try {
    if (-not ($Root -match '^[A-Za-z]:\\fullcast$')) {
        throw "this script only manages a folder named fullcast (got: $Root)"
    }

    # ----------------------------------------------------------------------
    # 1. Directory skeleton
    # ----------------------------------------------------------------------
    StepStart 1 "directories $Root\{app,voices,books,out}"
    $changed = $false
    $would = @()
    if (-not (Test-Path $Root)) {
        if ($DryRun) { $would += "create $Root" }
        else { New-Item -ItemType Directory -Path $Root -Force | Out-Null; $changed = $true }
    }
    foreach ($d in @('app', 'voices', 'books', 'out')) {
        $p = Join-Path $Root $d
        if (Test-Path $p) { continue }
        if ($DryRun) { $would += "create $p" }
        else { New-Item -ItemType Directory -Path $p -Force | Out-Null; $changed = $true }
    }
    Finish-Step -Changed $changed -WouldDo $would

    # ----------------------------------------------------------------------
    # 2. Python 3.10-3.12, venv, pip
    # ----------------------------------------------------------------------
    StepStart 2 'python 3.10-3.12 venv'
    $changed = $false
    $would = @()
    $venvReady = $false
    if (Test-Path $VenvPy) {
        $venvMinor = ((Invoke-NativeCapture -Exe $VenvPy -Arguments @('-c', $snipPyMinor)) -join '').Trim()
        if (-not $venvMinor) { throw "the venv at $Venv exists but will not run; remove $Venv and re-run" }
        if ($SupportedPythonMinors -notcontains $venvMinor) {
            throw "the venv at $Venv runs python $venvMinor, which this pipeline does not support; remove $Venv and re-run"
        }
        $venvReady = $true
    }
    if (-not $venvReady) {
        $py = Get-UsablePython
        if (-not $py) {
            if ($DryRun) {
                $would += "download $PyInstallerUrl and install python 3.11.9 into $PyInstallDir (current user only, silent)"
                $would += "create $Venv from the installed python 3.11"
            }
            else {
                Get-File -Url $PyInstallerUrl -OutFile $PyInstallerFile
                # The python.org installer returns 3010 when a reboot is merely
                # suggested; treat that as success (we never reboot).
                $null = Invoke-NativeCapture -Exe $PyInstallerFile -Arguments $PyInstallerArgs
                if ($script:NativeExit -ne 0 -and $script:NativeExit -ne 3010) {
                    throw "python 3.11.9 installer failed (exit code $script:NativeExit)"
                }
                if (-not (Test-Path (Join-Path $PyInstallDir 'python.exe'))) {
                    throw "the python installer finished but produced no $PyInstallDir\python.exe"
                }
                $changed = $true
                $py = Get-UsablePython
                if (-not $py) { throw 'python 3.10-3.12 is still not usable after installing 3.11.9' }
            }
        }
        if ($py) {
            if ($DryRun) {
                $would += "create $Venv with $($py.Path) (python $($py.Version))"
            }
            else {
                Invoke-Tool -Exe $py.Path -Arguments @('-m', 'venv', $Venv) -What 'venv creation'
                if (-not (Test-Path $VenvPy)) { throw "venv creation produced no $VenvPy" }
                $changed = $true
            }
        }
    }
    if (Test-Path $VenvPy) {
        $pipRaw = (Invoke-NativeCapture -Exe $VenvPy -Arguments @('-m', 'pip', '--version')) -join ' '
        $pipMajor = 0
        if ($pipRaw -match 'pip\s+(\d+)\.') { $pipMajor = [int]$Matches[1] }
        if ($pipMajor -lt 25) {
            if ($DryRun) { $would += 'upgrade pip inside the venv' }
            else {
                Invoke-Tool -Exe $VenvPy -Arguments @('-m', 'pip', 'install', '--upgrade', 'pip') -What 'pip upgrade'
                $changed = $true
            }
        }
    }
    Finish-Step -Changed $changed -WouldDo $would

    # ----------------------------------------------------------------------
    # 3. torch + torchaudio (CPU or CUDA wheels)
    # ----------------------------------------------------------------------
    $buildLabel = if ($Cuda) { 'cuda' } else { 'cpu' }
    StepStart 3 "torch + torchaudio ($buildLabel)"
    $changed = $false
    $would = @()
    $torchOk = $false
    if (Test-Path $VenvPy) {
        $torchNow = ((Invoke-NativeCapture -Exe $VenvPy -Arguments @('-c', $snipTorchVer)) -join '').Trim()
        if ($torchNow) {
            $parts = @($torchNow -split '\s+')
            if ($parts.Count -ge 2) {
                foreach ($pair in $TorchPairs) {
                    if ($parts[0] -notlike "$($pair.Torch)*") { continue }
                    if ($parts[1] -notlike "$($pair.TorchAudio)*") { continue }
                    $isCudaBuild = [bool]("$($parts[0])" -match '\+cu\d+')
                    if ($isCudaBuild -eq $Cuda.IsPresent) { $torchOk = $true }
                }
                if (-not $torchOk) {
                    Say "      note: found torch $($parts[0]) torchaudio $($parts[1]); the $buildLabel build is wanted"
                }
            }
        }
    }

    if ($torchOk) {
        Finish-Step
    }
    else {
        $plan = $null
        $planIndex = $null
        $noIndexFor = @()
        foreach ($pair in $TorchPairs) {
            if ($Cuda) {
                $idx = Resolve-CudaIndex -TorchVer $pair.Torch -AudioVer $pair.TorchAudio
                if (-not $idx) { $noIndexFor += "torch $($pair.Torch)"; continue }
                $planIndex = "https://download.pytorch.org/whl/$idx"
            }
            else {
                $planIndex = $CpuIndexUrl
            }
            $plan = $pair
            break
        }
        if (-not $plan) {
            if ($noIndexFor.Count -gt 0) {
                throw "no CUDA wheel index carries $($noIndexFor -join ', ') for cp311 win_amd64; try -CudaIndex with another cu version"
            }
            throw 'no supported torch/torchaudio pair is available'
        }
        if ($DryRun) {
            # Preview from the wheel indexes, not from the pair list, so the line
            # is the command that would actually succeed (torch 2.15.0 has no
            # torchaudio build, so the preview must skip it just like pip does).
            $planned = $null
            $indexNames = @()
            if ($Cuda) {
                $indexNames = if ($CudaIndex) { @($CudaIndex) } else { $CudaIndexPreference }
            }
            else { $indexNames = @('cpu') }
            foreach ($pair in $TorchPairs) {
                foreach ($idx in $indexNames) {
                    if (-not (Test-IndexPair -IndexName $idx -TorchVer $pair.Torch -AudioVer $pair.TorchAudio)) { continue }
                    $planned = "pip install torch==$($pair.Torch) torchaudio==$($pair.TorchAudio) --index-url https://download.pytorch.org/whl/$idx"
                    break
                }
                if ($planned) { break }
            }
            if (-not $planned) {
                throw "no PyTorch wheel index carries a cp311 win_amd64 torch/torchaudio pair (checked: $($indexNames -join ', '))"
            }
            $would += $planned
            Finish-Step -WouldDo $would
        }
        else {
            $installed = $false
            foreach ($pair in $TorchPairs) {
                if ($Cuda) {
                    $idx = Resolve-CudaIndex -TorchVer $pair.Torch -AudioVer $pair.TorchAudio
                    if (-not $idx) { continue }
                    $indexUrl = "https://download.pytorch.org/whl/$idx"
                }
                else {
                    $indexUrl = $CpuIndexUrl
                }
                try {
                    Invoke-Tool -Exe $VenvPy -What "torch install (torch $($pair.Torch))" -Arguments @(
                        '-m', 'pip', 'install',
                        "torch==$($pair.Torch)", "torchaudio==$($pair.TorchAudio)",
                        '--index-url', $indexUrl
                    )
                    $script:TorchIndexUrl = $indexUrl
                    $installed = $true
                    $changed = $true
                    break
                }
                catch {
                    # No cp311 win_amd64 wheel for this pair in that index.
                    Say "      note: $($_.Exception.Message)"
                }
            }
            if (-not $installed) {
                if ($noIndexFor.Count -gt 0) {
                    throw "no CUDA wheel index carries $($noIndexFor -join ', ') for cp311 win_amd64; try -CudaIndex with another cu version"
                }
                throw 'no supported torch/torchaudio pair could be installed'
            }
            Finish-Step -Changed $changed
        }
    }

    # ----------------------------------------------------------------------
    # 4. coqui-tts + transformers + friends
    # ----------------------------------------------------------------------
    StepStart 4 "coqui-tts[$CoquiTts] + transformers $Transformers"
    $changed = $false
    $would = @()
    $pyCheck = @"
import importlib
need = {"TTS": "$CoquiTts", "transformers": "$Transformers"}
bad = []
for mod, want in need.items():
    try:
        got = importlib.import_module(mod).__version__
    except Exception as e:
        bad.append("%s: %s" % (mod, e))
        continue
    if got != want:
        bad.append("%s %s != %s" % (mod, got, want))
for extra in ("numpy", "soundfile", "scipy", "rich", "psutil", "six"):
    try:
        importlib.import_module(extra)
    except Exception as e:
        bad.append("%s: %s" % (extra, e))
print("OK" if not bad else "BAD " + "; ".join(bad))
"@
    $depState = $null
    if (Test-Path $VenvPy) { $depState = Get-PyOutput $pyCheck }
    if ($depState -eq 'OK') {
        Finish-Step
    }
    else {
        # six: coqui-tts 0.27.5 imports it (TTS/tts/utils/text/punctuation.py)
        # without declaring it, so `import TTS` fails on a clean venv without it.
        $depArgs = @(
            '-m', 'pip', 'install',
            "coqui-tts[codec]==$CoquiTts",
            "transformers==$Transformers",
            'numpy', 'soundfile', 'scipy', 'rich', 'psutil', 'six',
            '--extra-index-url', $script:TorchIndexUrl
        )
        if ($DryRun) {
            $would += "pip install coqui-tts[codec]==$CoquiTts transformers==$Transformers numpy soundfile scipy rich psutil six --extra-index-url $($script:TorchIndexUrl)"
            Finish-Step -WouldDo $would
        }
        else {
            if ($depState) { Say "      note: $depState" }
            Invoke-Tool -Exe $VenvPy -What 'dependency install' -Arguments $depArgs
            # pip must not have swapped the build that step 3 installed.
            $after = ((Invoke-NativeCapture -Exe $VenvPy -Arguments @('-c', $snipTorchOne)) -join '').Trim()
            if ($after) {
                $wanted = if ($Cuda.IsPresent) { '\+cu\d+' } else { '\+cpu' }
                if ("$after" -notmatch $wanted) {
                    throw "pip replaced torch with $after during the dependency step; expected a $buildLabel build"
                }
            }
            Finish-Step -Changed $true
        }
    }

    # ----------------------------------------------------------------------
    # 5. FFmpeg (shared build: the av*.dll files sit next to the exes)
    # ----------------------------------------------------------------------
    StepStart 5 'ffmpeg (shared build)'
    $changed = $false
    $would = @()
    $haveFfmpeg = (Test-Path $FfmpegExe) -and (Test-Path $FfmpegProbe) -and
                  [bool](Get-ChildItem $FfmpegBin -Filter 'avutil*.dll' -ErrorAction SilentlyContinue | Select-Object -First 1)
    if ($haveFfmpeg) {
        Finish-Step
    }
    elseif ($DryRun) {
        $would += "download $FfmpegUrl and expand it into $FfmpegRoot"
        Finish-Step -WouldDo $would
    }
    else {
        $zip = Join-Path $Root 'downloads\ffmpeg-shared.zip'
        Get-File -Url $FfmpegUrl -OutFile $zip
        $extract = Join-Path $Root 'downloads\ffmpeg-extract'
        if (Test-Path $extract) { Assert-InRoot $extract; Remove-Item $extract -Recurse -Force }
        New-Item -ItemType Directory -Path $extract -Force | Out-Null
        Expand-Archive -Path $zip -DestinationPath $extract -Force
        $inner = Get-ChildItem $extract -Directory | Select-Object -First 1
        if (-not $inner) { throw "unexpected zip layout: no top-level folder in $extract" }
        if (Test-Path $FfmpegRoot) { Assert-InRoot $FfmpegRoot; Remove-Item $FfmpegRoot -Recurse -Force }
        Move-Item -Path $inner.FullName -Destination $FfmpegRoot
        Remove-Item $extract -Recurse -Force
        Remove-Item $zip -Force
        if (-not ((Test-Path $FfmpegExe) -and (Test-Path $FfmpegProbe))) {
            throw "ffmpeg/ffprobe missing after expanding into $FfmpegRoot"
        }
        if (@(Get-ChildItem $FfmpegBin -Filter '*.dll').Count -eq 0) {
            throw "no av*.dll in $FfmpegBin - a non-shared build was fetched"
        }
        Finish-Step -Changed $true
    }

    # ----------------------------------------------------------------------
    # 6. FFmpeg DLL discovery for torchaudio/torchcodec (venv-only fallback)
    # ----------------------------------------------------------------------
    StepStart 6 'FFmpeg DLL discovery for torchcodec'
    $would = @()
    if ($DryRun) {
        $siteCustomizeFile = Join-Path $Venv 'Lib\site-packages\sitecustomize.py'
        if (Test-Path $siteCustomizeFile) { Finish-Step }
        else {
            $would += 'test torchcodec audio decoding and, only if it fails, write sitecustomize.py inside the venv'
            Finish-Step -WouldDo $would
        }
    }
    else {
        if (-not (Test-Path $VenvPy)) { throw "no venv python at $VenvPy" }
        $sitePackages = Get-PyOutput 'import sysconfig; print(sysconfig.get_paths()["purelib"])'
        if (-not $sitePackages) { throw 'could not locate the venv site-packages directory' }
        $siteCustomize = Join-Path $sitePackages 'sitecustomize.py'
        $siteCustomizeBody = @"
# Created by windows/setup_winpc.ps1 - venv-only FFmpeg DLL lookup for torchcodec.
import os

_d = r"$FfmpegBin"
if os.path.isdir(_d):
    try:
        os.add_dll_directory(_d)
    except (AttributeError, OSError):
        pass
"@
        $tone = Join-Path $Root 'out\_ffmpeg_dll_probe.wav'
        $probeCode = @"
from torchcodec.decoders import AudioDecoder
d = AudioDecoder(r"$tone")
s = d.get_all_samples()
print("ok", tuple(s.data.shape))
"@
        $oldPath = $env:PATH
        $env:PATH = "$FfmpegBin;$env:PATH"
        $env:PYTHONUTF8 = '1'
        $changed = $false
        try {
            Invoke-Tool -Exe $FfmpegExe -What 'ffmpeg probe tone' -Arguments @(
                '-hide_banner', '-loglevel', 'error', '-y', '-f', 'lavfi',
                '-i', 'sine=f=440:d=1', '-ac', '1', '-ar', '16000', $tone)
            $null = Invoke-PyCode -Code $probeCode
            if ($script:NativeExit -ne 0) {
                Set-Content -Path $siteCustomize -Value $siteCustomizeBody -Encoding ASCII
                $null = Invoke-PyCode -Code $probeCode
                if ($script:NativeExit -eq 0) { $changed = $true }
                else { throw "torchcodec cannot load the FFmpeg DLLs from $FfmpegBin even with $siteCustomize in place" }
            }
        }
        finally {
            $env:PATH = $oldPath
            if (Test-Path $tone) { Remove-Item $tone -Force }
        }
        Finish-Step -Changed $changed
    }

    # ----------------------------------------------------------------------
    # 7. Cache the XTTS-v2 model (load only, never synthesise)
    # ----------------------------------------------------------------------
    StepStart 7 'XTTS-v2 model cache'
    $changed = $false
    $would = @()
    $cacheRoots = @()
    if ($env:TTS_HOME) { $cacheRoots += $env:TTS_HOME }
    if ($env:LOCALAPPDATA) { $cacheRoots += (Join-Path $env:LOCALAPPDATA 'tts') }
    if ($env:USERPROFILE) { $cacheRoots += (Join-Path $env:USERPROFILE '.local\share\tts') }
    $modelDir = ''
    foreach ($cr in $cacheRoots) {
        if (-not (Test-Path $cr)) { continue }
        foreach ($child in @(Get-ChildItem $cr -Directory -ErrorAction SilentlyContinue)) {
            if ($child.Name -like '*xtts_v2*' -and (Test-Path (Join-Path $child.FullName 'model.pth'))) {
                $modelDir = $child.FullName
                break
            }
        }
        if ($modelDir) { break }
    }

    if ($modelDir) {
        Finish-Step
    }
    elseif ($SkipModel) {
        Say '      skipped (-SkipModel)'
    }
    elseif ($DryRun) {
        $would += 'download the XTTS-v2 checkpoint (~1.8 GB) and load it once (no synthesis)'
        Finish-Step -WouldDo $would
    }
    else {
        $env:COQUI_TOS_AGREED = '1'
        $tmpDir = Join-Path $Root 'tmp'
        if (-not (Test-Path $tmpDir)) { New-Item -ItemType Directory -Path $tmpDir -Force | Out-Null }
        $loader = Join-Path $tmpDir '_model_load.py'
        Set-Content -Path $loader -Encoding ASCII -Value @"
# Load the XTTS-v2 checkpoint once so coqui caches it.  No synthesis.
from TTS.api import TTS

tts = TTS('$XttsModel')
print('MODEL_CACHED')
"@
        Invoke-Tool -Exe $VenvPy -Arguments @($loader) -What 'XTTS-v2 model download'
        $found = ''
        foreach ($cr in $cacheRoots) {
            if (-not (Test-Path $cr)) { continue }
            foreach ($child in @(Get-ChildItem $cr -Directory -ErrorAction SilentlyContinue)) {
                if ($child.Name -like '*xtts_v2*' -and (Test-Path (Join-Path $child.FullName 'model.pth'))) {
                    $found = $child.FullName
                    break
                }
            }
            if ($found) { break }
        }
        if (-not $found) { throw 'the model loaded but no XTTS-v2 cache directory appeared' }
        Finish-Step -Changed $true
    }

    if ($DryRun) { Say 'dry run complete (nothing was changed)' }
    else { Say 'setup complete' }
}
catch {
    $reason = ("$($_.Exception.Message)" -replace '\s+', ' ').Trim()
    [Console]::Error.WriteLine("ERROR: $reason")
    $exitCode = 1
}
finally {
    $tmpDir = Join-Path $Root 'tmp'
    if ((Test-Path $tmpDir) -and ((-not $DryRun) -or $script:CreatedTmp)) {
        Remove-Item $tmpDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}

exit $exitCode
