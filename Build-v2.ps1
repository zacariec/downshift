[CmdletBinding()]
param(
    [switch]$Test,
    [switch]$Smoke
)
$ErrorActionPreference = 'Stop'

Push-Location $PSScriptRoot
try {
    Write-Output 'Building Downshift (release)...'
    & cargo build --release --bin Downshift
    if ($LASTEXITCODE -ne 0) { throw "Cargo release build failed ($LASTEXITCODE)." }

    $exe = Join-Path $PSScriptRoot 'target\release\Downshift.exe'
    if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) {
        throw "Expected release binary missing: $exe"
    }
    $hash = (Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash
    $ver = (Get-Item -LiteralPath $exe).VersionInfo
    Write-Output "Built $exe"
    Write-Output "Product: $($ver.ProductName) | InternalName: $($ver.InternalName) | Version: $($ver.FileVersion)"
    Write-Output "SHA-256: $hash"

    if ($Test) {
        Write-Output 'Running Rust workspace unit and live read-only hardware tests...'
        & cargo test --workspace -- --nocapture
        if ($LASTEXITCODE -ne 0) { throw "Cargo tests failed ($LASTEXITCODE)." }
    }

    if ($Test -or $Smoke) {
        Write-Output 'Running hard read-only GUI & tray smoke test (--smoke)...'
        $info = New-Object System.Diagnostics.ProcessStartInfo
        $info.FileName = $exe
        $info.Arguments = '--smoke'
        $info.WorkingDirectory = $PSScriptRoot
        $info.UseShellExecute = $false
        $info.CreateNoWindow = $true
        $info.RedirectStandardOutput = $true
        $info.RedirectStandardError = $true
        $info.StandardOutputEncoding = [System.Text.Encoding]::UTF8
        $info.StandardErrorEncoding = [System.Text.Encoding]::UTF8
        $proc = [System.Diagnostics.Process]::Start($info)
        try {
            $outTask = $proc.StandardOutput.ReadToEndAsync()
            $errTask = $proc.StandardError.ReadToEndAsync()
            if (-not $proc.WaitForExit(30000)) {
                $proc.Kill()
                throw 'Downshift --smoke timed out.'
            }
            $stdout = $outTask.GetAwaiter().GetResult()
            $stderr = $errTask.GetAwaiter().GetResult()
            if ($stdout) { Write-Output $stdout.TrimEnd() }
            if ($stderr) { Write-Output $stderr.TrimEnd() }
            if ($proc.ExitCode -ne 0) {
                throw "Read-only GUI smoke test failed with exit code $($proc.ExitCode)."
            }
            Write-Output 'PASS native Win32 tray, native Slint tray + dashboard surfaces, live GPU & I/O audit, clean shutdown (read-only)'
        } finally {
            $proc.Dispose()
        }
    }
} finally {
    Pop-Location
}
