# Installs Yoink, puts it over a running one and removes it, and looks at every trace in Windows. It changes the PC it
# runs on, so it is only for one that is thrown away afterwards, such as GitHub's.
param(
    [Parameter(Mandatory)] [string] $Setup,
    [Parameter(Mandatory)] [string] $Pictures
)
$ErrorActionPreference = 'Stop'
if ($env:CI -ne 'true') { throw 'This changes the PC it runs on. It is only for GitHub''s.' }

$folder = Join-Path $env:ProgramFiles 'Yoink'
$program = Join-Path $folder 'yoink-app.exe'
$link = Join-Path $env:ProgramData 'Microsoft\Windows\Start Menu\Programs\Yoink.lnk'
$entry = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\{B1C1A5E2-6C0D-4C55-9A0F-6B1D0E7F42A7}_is1'
$log = Join-Path $env:LOCALAPPDATA 'Yoink\logs\yoink.log'
$script:failed = 0

function Check([string] $what, [scriptblock] $holds) {
    $result = try { [bool] (& $holds) } catch { Write-Host "    $_"; $false }
    if ($result) { Write-Host "  ok    $what" } else { Write-Host "  FAIL  $what"; $script:failed++ }
}

function Run([string] $exe, [string[]] $with) {
    $done = Start-Process $exe -ArgumentList $with -PassThru
    if (-not $done.WaitForExit(120000)) { $done.Kill(); return 'stuck' }
    $done.ExitCode
}

# What a function gives back is no list any more when it is only one. So whoever counts puts @() around it.
function Yoinks { @(Get-Process 'yoink-app' -ErrorAction SilentlyContinue) }
function Rules { @(Get-NetFirewallRule -DisplayName 'Yoink' -ErrorAction SilentlyContinue) }
function Tasks { @(Get-ScheduledTask -TaskPath '\Yoink\' -ErrorAction SilentlyContinue) }
function Wait-Until([scriptblock] $holds) {
    foreach ($n in 1..60) { if (& $holds) { return $true }; Start-Sleep -Milliseconds 250 }
    $false
}

# A button, switch or page of Yoink's window, by the name that a screen reader finds.
function Find-Control([string] $name) {
    $window = [System.Windows.Automation.AutomationElement]::RootElement.FindFirst('Children',
        (New-Object System.Windows.Automation.PropertyCondition ([System.Windows.Automation.AutomationElement]::ProcessIdProperty), @(Yoinks)[0].Id))
    if (-not $window) { return $null }
    $window.FindFirst('Descendants',
        (New-Object System.Windows.Automation.PropertyCondition ([System.Windows.Automation.AutomationElement]::NameProperty), $name))
}

function Use-Control([string] $name) {
    if (-not (Wait-Until { Find-Control $name })) { throw "there is no '$name'" }
    $control = Find-Control $name
    foreach ($pattern in [System.Windows.Automation.TogglePattern], [System.Windows.Automation.InvokePattern], [System.Windows.Automation.SelectionItemPattern]) {
        $can = $null
        if ($control.TryGetCurrentPattern($pattern::Pattern, [ref] $can)) {
            switch ($pattern.Name) { 'TogglePattern' { $can.Toggle() } 'InvokePattern' { $can.Invoke() } default { $can.Select() } }
            return
        }
    }
    throw "'$name' cannot be used"
}

function Is-On([string] $name) {
    $can = (Find-Control $name).GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern)
    $can.Current.ToggleState -eq 'On'
}

function Take-Picture([string] $name) {
    Add-Type -AssemblyName System.Windows.Forms, System.Drawing
    $area = [System.Windows.Forms.SystemInformation]::VirtualScreen
    $picture = New-Object System.Drawing.Bitmap $area.Width, $area.Height
    [System.Drawing.Graphics]::FromImage($picture).CopyFromScreen($area.Location, [System.Drawing.Point]::Empty, $area.Size)
    New-Item -ItemType Directory -Force $Pictures | Out-Null
    $picture.Save((Join-Path $Pictures "$name.png"))
}

function Start-Yoink {
    Remove-Item $log -ErrorAction SilentlyContinue
    Start-Process $program
    Wait-Until { (Test-Path $log) -and (Select-String 'listening port' $log -Quiet) }
}

Write-Host 'HOW IT LOOKS'
$page = Start-Process $Setup -PassThru
Start-Sleep 6
Take-Picture 'setup'
Get-Process | Where-Object { $_.Path -like '*Yoink-Setup*' } | Stop-Process -Force

Write-Host 'INSTALL'
$quiet = '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART'
$code = Run $Setup ($quiet + "/LOG=$env:RUNNER_TEMP\install.log")
Check "it ends well ($code)" { $code -eq 0 }
if ($code -ne 0) { Get-Content "$env:RUNNER_TEMP\install.log" -Tail 40 }
Check 'the program is in the folder for programs' { Test-Path $program }
Check 'with three licences' { @(Get-ChildItem (Join-Path $folder 'licenses')).Count -eq 3 }
Check 'only administrators can change it' {
    $others = (Get-Acl $program).Access | Where-Object { $_.IdentityReference -match 'Users|Everyone|ALL APPLICATION PACKAGES' }
    -not ($others | Where-Object { $_.FileSystemRights -match 'Write|Modify|FullControl|Delete' })
}
Check 'it is in the start menu' { Test-Path $link }
Check 'and in the list of installed apps, with its version' {
    $shown = Get-ItemProperty $entry
    $shown.DisplayName -eq 'Yoink' -and $shown.DisplayVersion -eq (Get-Item $program).VersionInfo.ProductVersion
}
Check 'other PCs reach it, on private networks only' {
    $rules = @(Rules)
    $rules.Count -eq 1 -and $rules[0].Profile -eq 'Private' -and $rules[0].Action -eq 'Allow' -and
        ($rules[0] | Get-NetFirewallApplicationFilter).Program -eq $program
}

Write-Host 'AGAIN, OVER A RUNNING ONE'
Check 'Yoink runs' { Start-Yoink }
Start-Sleep 3
Take-Picture 'yoink'
$code = Run $Setup $quiet
Check "it ends well ($code)" { $code -eq 0 }
Check 'the running one has quit' { @(Yoinks).Count -eq 0 }
Check 'there is still one rule' { @(Rules).Count -eq 1 }

Write-Host 'START WITH WINDOWS'
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
Check 'Yoink runs' { Start-Yoink }
Check 'the settings open' { Use-Control 'Settings'; Wait-Until { Find-Control 'Start Yoink with Windows' } }
# A failure would offer to try again.
Check 'GitHub is asked for a newer version, and answers' { Use-Control 'Check for updates'; Wait-Until { (Find-Control 'Check again') -or (Find-Control 'Update and restart') } }
Check 'the switch is off at first' { -not (Is-On 'Start Yoink with Windows') }
Check 'it can be turned on' { Use-Control 'Start Yoink with Windows'; Wait-Until { Is-On 'Start Yoink with Windows' } }
Take-Picture 'start-with-windows'
Check 'Windows has one task for that' { @(Tasks).Count -eq 1 }
Check 'with the rights and the time that Yoink needs' {
    $task = @(Tasks)[0]
    $how = $task.Settings
    $task.Principal.RunLevel -eq 'Highest' -and $task.Actions[0].Execute -eq $program -and $task.Actions[0].Arguments -eq '--with-windows' -and
        $how.Priority -eq 4 -and $how.ExecutionTimeLimit -eq 'PT0S' -and -not $how.DisallowStartIfOnBatteries -and -not $how.StopIfGoingOnBatteries
}
Check 'Yoink quits when it is asked to' { (Run $program '--quit') -eq 0 -and @(Yoinks).Count -eq 0 }
Remove-Item $log -ErrorAction SilentlyContinue
@(Tasks)[0] | Start-ScheduledTask
Check 'Windows starts it' { Wait-Until { (Test-Path $log) -and (Select-String 'listening port' $log -Quiet) } }
Start-Sleep 3
Check 'without a window' { @(Yoinks).Count -ge 1 -and -not (@(Yoinks) | Where-Object { $_.MainWindowHandle -ne 0 }) }
Take-Picture 'started-by-windows'
Check 'started once more it shows its window' { Start-Process $program; Wait-Until { @(Yoinks) | Where-Object { $_.MainWindowHandle -ne 0 } } }
Start-Sleep 2
Take-Picture 'started-once-more'
Check 'nobody else gets in until somebody here says so' { Use-Control 'Settings'; (Wait-Until { Find-Control 'Let paired devices control this PC' }) -and -not (Is-On 'Let paired devices control this PC') }
Check 'it can be turned off' { Use-Control 'Start Yoink with Windows'; Wait-Until { @(Tasks).Count -eq 0 } }
Check 'Yoink quits when it is asked to' { (Run $program '--quit') -eq 0 -and @(Yoinks).Count -eq 0 }

Write-Host 'REMOVE, WHILE IT RUNS AND STARTS WITH WINDOWS'
Check 'Yoink runs' { Start-Yoink }
$starts = New-ScheduledTaskAction -Execute $program -Argument '--with-windows'
foreach ($user in 'one', 'two') { Register-ScheduledTask -TaskPath '\Yoink' -TaskName $user -Action $starts | Out-Null }
Check 'two users start it with Windows' { @(Tasks).Count -eq 2 }
$code = Run (Join-Path $folder 'unins000.exe') $quiet
Check "it ends well ($code)" { $code -eq 0 }
Check 'the program is gone' { Wait-Until { -not (Test-Path $folder) } }
Check 'and does not run any more' { @(Yoinks).Count -eq 0 }
Check 'nor is it in the start menu' { -not (Test-Path $link) }
Check 'nor in the list of installed apps' { -not (Test-Path $entry) }
Check 'no rule is left' { @(Rules).Count -eq 0 }
Check 'nobody starts it with Windows' { @(Tasks).Count -eq 0 }
Check 'the settings are still there' { Test-Path (Join-Path $env:APPDATA 'Yoink') }

if ($script:failed) { Get-Content $log -Tail 30 -ErrorAction SilentlyContinue; throw "$($script:failed) checks failed" }
