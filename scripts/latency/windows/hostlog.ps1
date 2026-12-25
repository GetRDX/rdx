# The Windows host's latency file, for scripts/latency_windows.py (docs/latency-windows.md). Session 0, SSH, read only.
# size: the size in bytes of %LOCALAPPDATA%\RDX\development\logs\host-latency.log (0 when there is none).
# read: prints the file's bytes from Offset on, at most 1 MiB: when more than that was written, the last MiB, from its
# first whole line (the run's own session is the newest). The lines hold numbers only.
param([string]$Action, [long]$Offset = 0)
$ErrorActionPreference = 'Stop'
$Log = Join-Path $env:LOCALAPPDATA 'RDX\development\logs\host-latency.log'
$ReadLimit = 1048576

switch ($Action) {
    'size' {
        $size = 0
        if (Test-Path -LiteralPath $Log -PathType Leaf) { $size = (Get-Item -LiteralPath $Log).Length }
        [Console]::Out.WriteLine((@{ size = [long]$size } | ConvertTo-Json -Compress))
    }
    'read' {
        $stream = [IO.File]::Open($Log, [IO.FileMode]::Open, [IO.FileAccess]::Read,
            [IO.FileShare]'ReadWrite,Delete')
        try {
            # If the log was truncated or rotated since Offset was recorded, read from the beginning instead of past EOF.
            $effectiveOffset = if ($Offset -lt 0 -or $Offset -gt $stream.Length) { [long]0 } else { $Offset }
            $start = [Math]::Max($effectiveOffset, $stream.Length - $ReadLimit)
            $count = [int][Math]::Max(0, $stream.Length - $start)
            $text = ''
            if ($count -gt 0) {
                $buffer = New-Object byte[] $count
                [void]$stream.Seek($start, [IO.SeekOrigin]::Begin)
                $total = 0
                while ($total -lt $count) {
                    $n = $stream.Read($buffer, $total, $count - $total)
                    if ($n -le 0) { break }
                    $total += $n
                }
                $text = [Text.Encoding]::ASCII.GetString($buffer, 0, $total)
                if ($start -gt $effectiveOffset) {
                    # The cut may fall inside a line: drop that line's tail.
                    $newline = $text.IndexOf("`n")
                    $text = if ($newline -ge 0) { $text.Substring($newline + 1) } else { '' }
                }
            }
            [Console]::Out.Write($text)
        } finally { $stream.Dispose() }
    }
    default { throw "unknown action $Action" }
}
