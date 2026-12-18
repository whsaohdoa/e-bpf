param(
  [Parameter(Mandatory=$true)][int]$Port,
  [string]$ComposeFile = "docker-compose.yml",
  [string]$Service = "aya-dev"
)
$listener = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, $Port)
$listener.Start()
try {
  while ($true) {
    $client = $listener.AcceptTcpClient()
    $process = [System.Diagnostics.Process]::new()
    $process.StartInfo = [System.Diagnostics.ProcessStartInfo]::new()
    $process.StartInfo.FileName = "docker"
    $process.StartInfo.Arguments = "compose -p ebpf -f `"$ComposeFile`" exec -T $Service traffic console-relay --port $Port"
    $process.StartInfo.UseShellExecute = $false
    $process.StartInfo.RedirectStandardInput = $true
    $process.StartInfo.RedirectStandardOutput = $true
    $process.StartInfo.CreateNoWindow = $true
    [void]$process.Start()
    $network = $client.GetStream()
    $a = $network.CopyToAsync($process.StandardInput.BaseStream)
    $b = $process.StandardOutput.BaseStream.CopyToAsync($network)
    [Threading.Tasks.Task]::WaitAll(@($a, $b))
    $network.Dispose()
    $client.Dispose()
    if (!$process.HasExited) { $process.Kill() }
    $process.Dispose()
  }
} finally { $listener.Stop() }
