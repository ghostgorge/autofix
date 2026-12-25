# 启动程序，确认窗口出现且没有崩溃，并截图。
param(
    [Parameter(Mandatory)] [string] $Exe,
    [string] $Out = "screenshots"
)
$ErrorActionPreference = "Stop"
New-Item -ItemType Directory -Force $Out | Out-Null
$Exe = (Resolve-Path $Exe).Path

$log = Join-Path $env:LOCALAPPDATA "autofix\crash.log"
Remove-Item $log -ErrorAction SilentlyContinue
Start-Process $Exe

# 没有 OpenGL 的机器上程序会用 DirectX 重新启动自己，所以按名称找窗口。
$window = $null
foreach ($i in 1..60) {
    Start-Sleep 1
    $window = Get-Process autofix -ErrorAction SilentlyContinue |
        Where-Object { $_.MainWindowHandle -ne 0 } | Select-Object -First 1
    if ($window) { break }
}
if (Test-Path $log) { Get-Content $log }
if (-not $window) { throw "60 秒内没有出现窗口" }
Start-Sleep 20

Add-Type -AssemblyName System.Windows.Forms, System.Drawing
$screen = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
$image = New-Object System.Drawing.Bitmap $screen.Width, $screen.Height
[System.Drawing.Graphics]::FromImage($image).CopyFromScreen(0, 0, 0, 0, $image.Size)
$image.Save((Join-Path (Resolve-Path $Out) "window.png"))

$window.Refresh()
if ($window.HasExited) { throw "程序启动后退出了" }
Get-CimInstance Win32_Process -Filter "Name='autofix.exe'" | ForEach-Object { "运行中：$($_.CommandLine)" }
"窗口标题：$($window.MainWindowTitle)，内存 $([int]($window.WorkingSet64 / 1MB)) MB"

[void] $window.CloseMainWindow()
if (-not $window.WaitForExit(20000)) { throw "关闭窗口后程序没有退出" }
if (Test-Path $log) { throw "程序运行中发生了错误" }
$cache = Join-Path $env:LOCALAPPDATA "autofix\index.bin"
if (-not (Test-Path $cache)) { throw "退出后没有保存索引" }
"索引缓存 $([int]((Get-Item $cache).Length / 1MB)) MB"
