# Replaces an installed Virtual Display Driver with the 24.12.24 release, the
# one that works on Windows 10. Run as administrator. -Check changes nothing.
# -DriverDir is the unpacked driver from
# https://github.com/VirtualDrivers/Virtual-Display-Driver/releases/tag/24.12.24
param(
    [Parameter(Mandatory)][string]$DriverDir,
    [switch]$Check
)
$ErrorActionPreference = 'Stop'

function Get-Vdd { Get-CimInstance Win32_PnPSignedDriver -Filter "DeviceName='Virtual Display Driver'" | Select-Object -First 1 }
function Stop-Here($text) { Write-Host "STOPPED: $text" -ForegroundColor Red; exit 1 }

$inf = Join-Path $DriverDir 'MttVDD.inf'
if (-not (Test-Path $inf)) { Stop-Here "no driver in $DriverDir" }
if ((Get-AuthenticodeSignature (Join-Path $DriverDir 'mttvdd.cat')).Status -ne 'Valid') { Stop-Here 'the driver signature is not valid' }
$old = Get-Vdd
if (-not $old) { Stop-Here 'no Virtual Display Driver device found; this script only replaces an installed one' }
Write-Host "Installed now: $($old.DriverVersion) ($($old.InfName)), device $($old.DeviceID)"
if ($Check) { Write-Host 'Check only: nothing changed.'; exit 0 }

$me = [Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()
if (-not $me.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { Stop-Here 'run this as administrator' }

# Resolutions the display offers, each at the global rates below plus its own.
# Few on purpose: with too many, Windows rejects the display.
$dir = 'C:\VirtualDisplayDriver'; $xml = "$dir\vdd_settings.xml"
New-Item -ItemType Directory -Force $dir | Out-Null
if (Test-Path $xml) { Copy-Item $xml "$xml.$(Get-Date -Format yyyyMMdd-HHmmss).bak" }
$modes = foreach ($m in @(5120, 1440), @(3840, 2160), @(2560, 1440), @(1920, 1080)) {
    "        <resolution><width>$($m[0])</width><height>$($m[1])</height><refresh_rate>30</refresh_rate></resolution>"
}
@"
<?xml version='1.0' encoding='utf-8'?>
<vdd_settings>
    <monitors><count>1</count></monitors>
    <gpu><friendlyname>default</friendlyname></gpu>
    <global>
        <g_refresh_rate>60</g_refresh_rate>
        <g_refresh_rate>144</g_refresh_rate>
    </global>
    <resolutions>
$($modes -join "`r`n")
    </resolutions>
    <options>
        <CustomEdid>false</CustomEdid>
        <PreventSpoof>false</PreventSpoof>
        <EdidCeaOverride>false</EdidCeaOverride>
        <HardwareCursor>true</HardwareCursor>
        <SDR10bit>false</SDR10bit>
        <HDRPlus>false</HDRPlus>
        <logging>false</logging>
        <debuglogging>false</debuglogging>
    </options>
</vdd_settings>
"@ | ForEach-Object { [IO.File]::WriteAllText($xml, $_, (New-Object Text.UTF8Encoding $false)) }

if ($old.DriverVersion -ne '11.30.4.434') {
    # The replacement goes in first, so Windows can fall back to it.
    pnputil /add-driver $inf
    if (-not (pnputil /enum-drivers | Select-String -SimpleMatch '11.30.4.434')) { Stop-Here 'Windows did not accept the driver; nothing was removed' }
    pnputil /delete-driver $old.InfName /uninstall
    pnputil /scan-devices
    Start-Sleep 3
    $now = Get-Vdd
    if (-not $now -or $now.DriverVersion -ne '11.30.4.434') { pnputil /add-driver $inf /install; Start-Sleep 3 }
} else {
    pnputil /restart-device $old.DeviceID
}

Start-Sleep 3
$now = Get-Vdd
if (-not $now -or $now.DriverVersion -ne '11.30.4.434') { Stop-Here "the driver is now '$($now.DriverVersion)', not 11.30.4.434; a restart of Windows may be needed" }
Write-Host "Driver: $($now.DriverVersion)" -ForegroundColor Green
$screen = Get-PnpDevice -Class Monitor -PresentOnly -ErrorAction SilentlyContinue | Where-Object {
    (Get-PnpDeviceProperty -InstanceId $_.InstanceId -KeyName DEVPKEY_Device_Parent -ErrorAction SilentlyContinue).Data -eq $now.DeviceID
}
if ($screen) { Write-Host 'The virtual display is connected. Now connect with craftsec.' -ForegroundColor Green }
else { Write-Host 'No virtual display yet. Restart Windows and connect with craftsec.' -ForegroundColor Yellow }
