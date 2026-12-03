<#
.SYNOPSIS
    Shows what a WireGuard tunnel does to a program's connections on a
    Windows machine.

.DESCRIPTION
    Runs the same small set of connections five times and writes down what
    each one returned:

    1. as the machine is;
    2. with a Windows Firewall rule that blocks sending to the addresses used;
    3. with a WireGuard tunnel that takes every IPv4 address (0.0.0.0/0),
       which makes WireGuard block what doesn't go through the tunnel;
    4. with a WireGuard tunnel that takes every IPv4 address as two halves
       (0.0.0.0/1 and 128.0.0.0/1), which WireGuard doesn't treat that way;
    5. as the machine is again.

    The connections: a TCP connection and a UDP packet to the machine's
    gateway and to a neighbouring address on its own network, a UDP packet to
    the address speakers are searched on (239.255.255.250:1900), a TCP
    connection to an address on the internet, and the address Windows would
    send from toward the gateway and toward the internet.

    The tunnels have a peer that doesn't exist, so nothing is sent through
    them. Each tunnel is removed after its round; a second process removes it
    after 45 seconds in any case, because the machine can't reach anything
    while the first tunnel is up.

.PARAMETER Out
    The folder for the record (probe.txt).
#>
param(
    [string]$Out = (Join-Path $env:TEMP "vpn-probe"),
    [string]$Installer = "https://download.wireguard.com/windows-client/wireguard-amd64-1.1.1.msi"
)

$ErrorActionPreference = "Stop"
New-Item -ItemType Directory -Force -Path $Out | Out-Null
$record = Join-Path $Out "probe.txt"

function Say([string]$line) {
    $stamp = (Get-Date).ToUniversalTime().ToString("HH:mm:ss.fff")
    $text = "$stamp $line"
    Add-Content -Path $record -Value $text -Encoding ascii
    Write-Host $text
}

function Get-SocketError($err) {
    $e = $err.Exception
    while ($e -and -not ($e -is [System.Net.Sockets.SocketException])) { $e = $e.InnerException }
    if ($e) { return "$($e.SocketErrorCode) ($($e.ErrorCode))" }
    "another error: $($err.Exception.Message)"
}

function New-Socket([string]$kind) {
    $family = [System.Net.Sockets.AddressFamily]::InterNetwork
    if ($kind -eq "tcp") {
        return New-Object System.Net.Sockets.Socket($family, [System.Net.Sockets.SocketType]::Stream, [System.Net.Sockets.ProtocolType]::Tcp)
    }
    New-Object System.Net.Sockets.Socket($family, [System.Net.Sockets.SocketType]::Dgram, [System.Net.Sockets.ProtocolType]::Udp)
}

function Test-Tcp([string]$ip, [int]$port) {
    $wait = 2500
    $s = New-Socket "tcp"
    $watch = [System.Diagnostics.Stopwatch]::StartNew()
    try {
        $r = $s.BeginConnect($ip, $port, $null, $null)
        if (-not $r.AsyncWaitHandle.WaitOne($wait)) { return "no answer within $wait ms" }
        $s.EndConnect($r)
        return "connected after $($watch.ElapsedMilliseconds) ms"
    } catch {
        return "error $(Get-SocketError $_) after $($watch.ElapsedMilliseconds) ms"
    } finally {
        $s.Close()
    }
}

function Test-Udp([string]$from, [string]$ip, [int]$port) {
    $s = New-Socket "udp"
    try {
        $s.Bind((New-Object System.Net.IPEndPoint([System.Net.IPAddress]::Parse($from), 0)))
        $to = New-Object System.Net.IPEndPoint([System.Net.IPAddress]::Parse($ip), $port)
        $n = $s.SendTo([byte[]](1, 2, 3, 4), $to)
        return "sent $n bytes"
    } catch {
        return "error $(Get-SocketError $_)"
    } finally {
        $s.Close()
    }
}

function Get-SourceToward([string]$ip) {
    $s = New-Socket "udp"
    try {
        $s.Connect($ip, 9)
        return $s.LocalEndPoint.Address.ToString()
    } catch {
        return "error $(Get-SocketError $_)"
    } finally {
        $s.Close()
    }
}

function Invoke-Round([string]$label) {
    Say "--- $label"
    foreach ($a in Get-NetAdapter) {
        Say "adapter '$($a.Name)': '$($a.InterfaceDescription)', type $($a.InterfaceType), $($a.Status)"
    }
    try {
        foreach ($p in Get-NetConnectionProfile) {
            Say "network '$($p.Name)' on '$($p.InterfaceAlias)': $($p.NetworkCategory), IPv4 $($p.IPv4Connectivity)"
        }
    } catch {
        Say "networks: not listed ($($_.Exception.Message))"
    }
    Say "Windows sends from $(Get-SourceToward $script:Gateway) toward the gateway $script:Gateway"
    Say "Windows sends from $(Get-SourceToward $script:Neighbour) toward the neighbour $script:Neighbour"
    Say "Windows sends from $(Get-SourceToward '8.8.8.8') toward 8.8.8.8"
    Say "TCP to the gateway, port 80: $(Test-Tcp $script:Gateway 80)"
    Say "TCP to the neighbour, port 80: $(Test-Tcp $script:Neighbour 80)"
    Say "TCP to 1.1.1.1, port 443: $(Test-Tcp '1.1.1.1' 443)"
    Say "UDP from $script:Own to the gateway: $(Test-Udp $script:Own $script:Gateway 9)"
    Say "UDP from $script:Own to the neighbour: $(Test-Udp $script:Own $script:Neighbour 9)"
    Say "UDP from $script:Own to 239.255.255.250:1900: $(Test-Udp $script:Own '239.255.255.250' 1900)"
    Say "UDP from any address to 239.255.255.250:1900: $(Test-Udp '0.0.0.0' '239.255.255.250' 1900)"
}

function Invoke-TunnelRound([string]$name, [string]$allowed, [string]$label) {
    $wireguard = "C:\Program Files\WireGuard\wireguard.exe"
    $wg = "C:\Program Files\WireGuard\wg.exe"
    $private = (& $wg genkey).Trim()
    $peer = ((& $wg genkey) | & $wg pubkey).Trim()
    $conf = Join-Path $Out "$name.conf"
    $lines = @(
        "[Interface]",
        "PrivateKey = $private",
        "Address = 10.99.0.2/32",
        "",
        "[Peer]",
        "PublicKey = $peer",
        "AllowedIPs = $allowed",
        "Endpoint = 192.0.2.1:51820"
    )
    Set-Content -Path $conf -Value $lines -Encoding ascii
    # The net under the round: this process removes the tunnel after 45
    # seconds whatever happens here.
    $net = "Start-Sleep -Seconds 45; & '$wireguard' /uninstalltunnelservice $name"
    Start-Process -FilePath "powershell.exe" -ArgumentList @("-NoProfile", "-Command", $net) -WindowStyle Hidden
    try {
        & $wireguard /installtunnelservice $conf
        $up = $false
        for ($i = 0; $i -lt 40 -and -not $up; $i++) {
            Start-Sleep -Milliseconds 250
            $up = [bool](Get-NetAdapter -Name $name -ErrorAction SilentlyContinue | Where-Object { $_.Status -eq "Up" })
        }
        Say "the tunnel '$name' (AllowedIPs = $allowed) is $(if ($up) { 'up' } else { 'not up after 10 s' })"
        Start-Sleep -Seconds 2
        Invoke-Round $label
    } finally {
        & $wireguard /uninstalltunnelservice $name
        for ($i = 0; $i -lt 40; $i++) {
            if (-not (Get-NetAdapter -Name $name -ErrorAction SilentlyContinue)) { break }
            Start-Sleep -Milliseconds 250
        }
        Start-Sleep -Seconds 3
        Remove-Item -Path $conf -Force -ErrorAction SilentlyContinue
        Say "the tunnel '$name' is removed"
    }
}

$cfg = Get-NetIPConfiguration | Where-Object { $_.IPv4DefaultGateway -and $_.NetAdapter.Status -eq "Up" } | Select-Object -First 1
if (-not $cfg) { throw "this machine has no adapter with a gateway" }
$script:Own = ($cfg.IPv4Address | Select-Object -First 1).IPAddress
$script:Gateway = ($cfg.IPv4DefaultGateway | Select-Object -First 1).NextHop
$parts = $script:Own.Split(".")
$last = [int]$parts[3]
$other = if ($last -lt 250) { $last + 1 } else { $last - 1 }
$script:Neighbour = "$($parts[0]).$($parts[1]).$($parts[2]).$other"
Say "this machine: $script:Own on '$($cfg.InterfaceAlias)', prefix /$(($cfg.IPv4Address | Select-Object -First 1).PrefixLength), gateway $script:Gateway, neighbour $script:Neighbour"

Invoke-Round "1. as the machine is"

$before = Get-NetFirewallProfile | ForEach-Object { [pscustomobject]@{ Name = $_.Name; Enabled = $_.Enabled } }
Say "Windows Firewall before: $(($before | ForEach-Object { "$($_.Name) $($_.Enabled)" }) -join ', ')"
try {
    Set-NetFirewallProfile -All -Enabled True
    $null = New-NetFirewallRule -DisplayName "vpn-probe-block" -Direction Outbound -Action Block -RemoteAddress @($script:Gateway, $script:Neighbour, "239.255.255.250")
    Start-Sleep -Seconds 2
    Invoke-Round "2. a Windows Firewall rule blocks sending to the gateway, the neighbour and 239.255.255.250"
} finally {
    Remove-NetFirewallRule -DisplayName "vpn-probe-block" -ErrorAction SilentlyContinue
    foreach ($p in $before) { Set-NetFirewallProfile -Name $p.Name -Enabled $p.Enabled }
    Start-Sleep -Seconds 2
}

$msi = Join-Path $Out "wireguard.msi"
Invoke-WebRequest -Uri $Installer -OutFile $msi -UseBasicParsing
$setup = Start-Process -FilePath "msiexec.exe" -ArgumentList @("/i", "`"$msi`"", "/qn", "DO_NOT_LAUNCH=1") -Wait -PassThru
Say "WireGuard's installer ($Installer) ended with code $($setup.ExitCode)"
Remove-Item -Path $msi -Force -ErrorAction SilentlyContinue

Invoke-TunnelRound "probefull" "0.0.0.0/0" "3. a WireGuard tunnel that takes 0.0.0.0/0"
Invoke-TunnelRound "probehalf" "0.0.0.0/1, 128.0.0.0/1" "4. a WireGuard tunnel that takes 0.0.0.0/1 and 128.0.0.0/1"
Invoke-Round "5. as the machine is again"
