# Shared helpers for the development Windows build scripts. Dot-source this file.
# Nothing here installs, launches, or changes firewall, Tailscale, services, or the registry.

$Channel = 'development'
# Reserved names (RFC 6761): the CLI refuses non-HTTPS pins and these hosts never resolve,
# so a development CLI installs only archives seeded into its private component cache.
$HostPlaceholderUrl = 'https://example.invalid/rdx-host-development-win32-x64.tar.gz'

# The base a distributable development build pins its downloadable components under. The CLI
# refuses anything but HTTPS, so reject a base it would refuse; a trailing slash is dropped so the
# joined URL never contains "//".
function ConvertTo-ComponentBaseUrl([string]$BaseUrl) {
    $uri = $null
    if (-not [Uri]::TryCreate($BaseUrl, [UriKind]::Absolute, [ref]$uri) -or $uri.Scheme -ne 'https' -or
        -not $uri.Host -or $uri.UserInfo -or $BaseUrl -match '[?#\s]') {
        throw "-ComponentBaseUrl must be an absolute https URL without credentials, query, fragment or spaces: $BaseUrl"
    }
    $BaseUrl.TrimEnd('/')
}

# The pin URL of one component archive. Without a base the reserved placeholder stays, so the CLI
# installs only what is seeded; with one, the URL is where the packaging step publishes the archive,
# named like the CLI's cache entry for it.
function Get-ComponentUrl([string]$BaseUrl, [string]$Sha256, [string]$PlaceholderUrl) {
    if (-not $BaseUrl) { return $PlaceholderUrl }
    $hash = $Sha256.ToLowerInvariant()
    if ($hash -notmatch '^[0-9a-f]{64}$') { throw "Not a SHA-256 digest: $Sha256" }
    "$BaseUrl/components/archive-$hash.tar.gz"
}

# Whether the rdx.exe built next updates itself when its interface opens (RDX_AUTO_UPDATE, read
# when it is compiled). Only a distributable build, one with a component base, does: any other
# would be replaced by the published build. A value inherited from the shell is cleared.
function Set-AutoUpdateBuild([string]$ComponentBaseUrl) {
    if ($ComponentBaseUrl) { $env:RDX_AUTO_UPDATE = '1' } else { Remove-Item Env:RDX_AUTO_UPDATE -ErrorAction SilentlyContinue }
}

# Where the rdx.exe built next reads `rdx update` from (RDX_UPDATE_BASE_URL, read when it is compiled).
# A distributable build, one with a component base, updates from where its components are published,
# not from the channel's own address; any other keeps the default. A value inherited from the shell
# is cleared. The base is the one ConvertTo-ComponentBaseUrl returned.
function Set-UpdateBaseBuild([string]$ComponentBaseUrl) {
    if ($ComponentBaseUrl) { $env:RDX_UPDATE_BASE_URL = $ComponentBaseUrl } else { Remove-Item Env:RDX_UPDATE_BASE_URL -ErrorAction SilentlyContinue }
}

# The account service and plan key the build compiles in (RDX_ACCOUNT_URL, RDX_ACCOUNT_ANON_KEY and
# RDX_GUEST_PLAN_KEY, read by the build scripts of crates/rdx-account and crates/rdx-guest-link). They are taken
# from the shell's environment, which every cargo build below inherits, and never from a parameter, so no
# command line the script is given carries them. All three or none: a build without them is made and locks app
# streaming and the agent server (docs/app-plans.md). Only whether they are set is said, never their values;
# their form is checked by the build scripts.
function Assert-AccountBuildEnvironment {
    $names = 'RDX_ACCOUNT_URL', 'RDX_ACCOUNT_ANON_KEY', 'RDX_GUEST_PLAN_KEY'
    $missing = @($names | Where-Object { -not [Environment]::GetEnvironmentVariable($_) })
    if ($missing.Count -eq $names.Count) {
        Write-Warning 'None of RDX_ACCOUNT_URL, RDX_ACCOUNT_ANON_KEY and RDX_GUEST_PLAN_KEY is set: this build will lock app streaming and the agent server.'
    } elseif ($missing.Count -gt 0) {
        throw "Set all of RDX_ACCOUNT_URL, RDX_ACCOUNT_ANON_KEY and RDX_GUEST_PLAN_KEY or none; not set: $($missing -join ', ')."
    }
}

# No shipped binary may carry the build account's name. rustc writes the source path of a panic and of a
# registry crate into the binary, so the home folder, the cargo registry and the checkout are remapped to fixed
# names. Cargo reads CARGO_ENCODED_RUSTFLAGS first and ignores RUSTFLAGS once it is set, so the flags the
# shell already set are merged into it, never dropped. A flag only one target takes
# (CARGO_TARGET_<triple>_RUSTFLAGS) cannot be carried over, so it stops the build instead of being lost.
$RustFlagSeparator = [string][char]0x1f

function Get-RustFlags {
    $perTarget = @(Get-ChildItem Env: | Where-Object { $_.Name -like 'CARGO_TARGET_*_RUSTFLAGS' -and $_.Value })
    if ($perTarget.Count -gt 0) {
        throw "$($perTarget[0].Name) is set and its flags cannot be kept beside the path remapping; unset it, or put its flags in RUSTFLAGS."
    }
    if ($env:CARGO_ENCODED_RUSTFLAGS) { return @($env:CARGO_ENCODED_RUSTFLAGS -split $RustFlagSeparator) }
    foreach ($text in @($env:RUSTFLAGS, $env:CARGO_BUILD_RUSTFLAGS)) {
        if ($text) { return @($text -split '\s+' | Where-Object { $_ }) }
    }
    @()
}

# The remaps, the most specific last: rustc uses the last mapping that matches.
function Get-BuildPathRemaps([string]$Source) {
    $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
    @("--remap-path-prefix=$env:USERPROFILE=/rdx-home",
      "--remap-path-prefix=$(Join-Path $cargoHome 'registry')=/rdx-registry",
      "--remap-path-prefix=$Source=/rdx-source")
}

# C that dependencies build (aws-lc for TLS, libopus for sound) writes __FILE__ into assertion text, outside
# rustc's remap. MSVC's cl trims a path prefix from it with /d1trimfile, which the cc crate and CMake take from
# CFLAGS and CXXFLAGS. The flag cannot carry a path with whitespace, which they would split.
#
# It changes this process's environment, and returns what it replaced, for Restore-BuildEnvironment: a script that
# an interactive shell ran leaves the shell's own RUSTFLAGS, CFLAGS and CXXFLAGS as they were.
$BuildEnvironmentNames = @('RUSTFLAGS', 'CARGO_BUILD_RUSTFLAGS', 'CARGO_ENCODED_RUSTFLAGS', 'CFLAGS', 'CXXFLAGS')

function Set-BuildPathRemap([string]$Source) {
    $saved = @{}
    foreach ($name in $BuildEnvironmentNames) { $saved[$name] = [Environment]::GetEnvironmentVariable($name) }
    $remaps = @(Get-BuildPathRemaps $Source)
    $kept = @(Get-RustFlags | Where-Object { $remaps -notcontains $_ })
    $env:CARGO_ENCODED_RUSTFLAGS = ($kept + $remaps) -join $RustFlagSeparator
    Remove-Item Env:RUSTFLAGS, Env:CARGO_BUILD_RUSTFLAGS -ErrorAction SilentlyContinue
    $trims = @($env:USERPROFILE, $Source | Where-Object { $_ -and $_ -notmatch '\s' } | ForEach-Object { "/d1trimfile:$_" })
    if ($trims.Count -lt 2) {
        Write-Warning 'The C compiler is not told to hide the home folder or the checkout: a path with whitespace cannot go in CFLAGS, so a later "holds N build path occurrences" refusal may be about C code.'
    }
    foreach ($name in 'CFLAGS', 'CXXFLAGS') {
        $present = @([Environment]::GetEnvironmentVariable($name) -split '\s+' | Where-Object { $_ })
        [Environment]::SetEnvironmentVariable($name, (($present + @($trims | Where-Object { $present -notcontains $_ })) -join ' '))
    }
    $saved
}

function Restore-BuildEnvironment([hashtable]$Saved) {
    foreach ($name in $BuildEnvironmentNames) { [Environment]::SetEnvironmentVariable($name, $Saved[$name]) }
}

# Runs a build step with more rustc flags than the shell has (each a separate argument, as rustc takes them),
# then puts the flags back.
function Invoke-WithRustFlags([string[]]$Extra, [scriptblock]$Command) {
    $before = $env:CARGO_ENCODED_RUSTFLAGS
    $env:CARGO_ENCODED_RUSTFLAGS = (@(Get-RustFlags) + $Extra) -join $RustFlagSeparator
    try { & $Command } finally {
        if ($null -eq $before) { Remove-Item Env:CARGO_ENCODED_RUSTFLAGS -ErrorAction SilentlyContinue } else { $env:CARGO_ENCODED_RUSTFLAGS = $before }
    }
}

# How often the home folder or the checkout is spelled out in a file: a count, never the text. The file is read
# as Latin-1, which maps every byte to one character, so the UTF-8 bytes of a path are found as they are written,
# and its UTF-16 spelling too (MSVC's wide strings).
function Get-BuildPathCount([string]$File, [string]$Source) {
    $latin1 = [Text.Encoding]::GetEncoding(28591)
    $roots = @($env:USERPROFILE)
    if (-not ($Source + '\').StartsWith($env:USERPROFILE + '\', [StringComparison]::OrdinalIgnoreCase)) { $roots += $Source }
    $text = $latin1.GetString([IO.File]::ReadAllBytes($File))
    $count = 0
    foreach ($root in $roots) {
        foreach ($spelling in @($root, $root.Replace('\', '/'))) {
            foreach ($encoding in @([Text.Encoding]::UTF8, [Text.Encoding]::Unicode)) {
                $needle = $latin1.GetString($encoding.GetBytes($spelling))
                $at = $text.IndexOf($needle, [StringComparison]::OrdinalIgnoreCase)
                while ($at -ge 0) {
                    $count++
                    $at = $text.IndexOf($needle, $at + 1, [StringComparison]::OrdinalIgnoreCase)
                }
            }
        }
    }
    $count
}

# Stops the build when a binary that ships still holds a build path; the remapping should have removed every one.
function Assert-NoBuildPath([string[]]$Files, [string]$Source) {
    foreach ($file in $Files) {
        $count = Get-BuildPathCount $file $Source
        if ($count -gt 0) { throw "$(Split-Path -Leaf $file) holds $count build path occurrences." }
    }
}

function Invoke-Checked([string]$What, [scriptblock]$Command) {
    Write-Host $What
    # Out-Host keeps tool output visible without leaking into a function's return value.
    & $Command | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "$What failed with exit code $LASTEXITCODE." }
}

# Builds the GPUI interface (apps\interface, a Cargo workspace of its own) for the channel RDX_BUILD_CHANNEL names,
# without its `development` feature (that adds the --fault switches, which a package refuses), with the static C
# runtime, and returns the program. The caller runs it from the checkout, with the path remapping in place
# (Set-BuildPathRemap). GPUI's build compiles its shaders with fxc.exe, so the Windows SDK must be installed.
function Build-InterfaceProgram([string]$Source, [string]$TargetDir, [string[]]$Features = @()) {
    # --target keeps the static C runtime off build scripts and proc macros, as the app is built.
    $featureArgs = if ($Features.Count -gt 0) { @('--features', ($Features -join ',')) } else { @() }
    Invoke-WithRustFlags @('-C', 'target-feature=+crt-static') {
        Invoke-Checked 'Building rdx-interface.exe with the static C runtime.' {
            cargo build --release --locked --manifest-path apps\interface\Cargo.toml -p rdx-interface @featureArgs --target x86_64-pc-windows-msvc
        }
    }
    $exe = Join-Path $TargetDir 'x86_64-pc-windows-msvc\release\rdx-interface.exe'
    Assert-NoBuildPath @($exe) $Source
    $exe
}

# Match the ACLs the CLI gives its component root: owned by the user; user, SYSTEM, and
# Administrators only; inheritance removed. The CLI rejects any other owner or grant.
function Set-PrivateAcl([string]$Path, [bool]$IsDirectory) {
    $sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
    $inherit = if ($IsDirectory) { 'OICI' } else { '' }
    $security = if ($IsDirectory) { New-Object Security.AccessControl.DirectorySecurity } else { New-Object Security.AccessControl.FileSecurity }
    $security.SetSecurityDescriptorSddlForm("O:${sid}D:P(A;$inherit;FA;;;SY)(A;$inherit;FA;;;BA)(A;$inherit;FA;;;$sid)")
    Set-Acl -LiteralPath $Path -AclObject $security
    $applied = Get-Acl -LiteralPath $Path
    $allowed = @($sid, 'S-1-5-18', 'S-1-5-32-544')
    $owner = $applied.GetOwner([Security.Principal.SecurityIdentifier]).Value
    $grants = $applied.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier])
    if ($owner -ne $sid -or -not $applied.AreAccessRulesProtected -or
        @($grants | Where-Object { $allowed -notcontains $_.IdentityReference.Value }).Count -gt 0) {
        throw "Could not make $Path private to the current user."
    }
}

function Get-ComponentRoot {
    Join-Path $env:LOCALAPPDATA "RDX\$Channel\components"
}

function Initialize-ComponentRoot {
    # Only directories this script creates get new ACLs; existing ones are left for the CLI to check.
    $path = $env:LOCALAPPDATA
    foreach ($name in @('RDX', $Channel, 'components')) {
        $path = Join-Path $path $name
        if (-not (Test-Path -LiteralPath $path)) {
            New-Item -ItemType Directory $path | Out-Null
            Set-PrivateAcl $path $true
        }
    }
}

# Adds a pinned archive to the private cache the CLI reads before downloading. Existing
# cache files are never replaced; the CLI rejects any that do not match its compiled pin.
function Add-SeededArchive([string]$Archive, [string]$Sha256, [string]$Label) {
    $cached = Join-Path (Get-ComponentRoot) "archive-$Sha256.tar.gz"
    if (Test-Path -LiteralPath $cached) {
        Write-Host "The pinned $Label archive is already cached."
        return
    }
    Initialize-ComponentRoot
    $partial = Join-Path (Get-ComponentRoot) ".archive-seed-$([Guid]::NewGuid().ToString('N'))"
    Copy-Item -LiteralPath $Archive $partial
    Set-PrivateAcl $partial $false
    Move-Item -LiteralPath $partial -Destination $cached
    Write-Host "Seeded the pinned $Label archive into the component cache."
}

function Get-LatestStage([string]$Source, [string]$Kind) {
    Get-ChildItem (Join-Path $Source "target\windows\$Kind\$Channel") -Directory -Filter 'stage-*' |
        Sort-Object LastWriteTime -Descending | Select-Object -First 1
}

function Write-Catalog([hashtable]$Catalog, [string]$Path) {
    [IO.File]::WriteAllText($Path, (($Catalog | ConvertTo-Json) + "`n"))
}

# A zip of every file under $Folder, at the zip's root, with '/' separators and in a fixed order, as rdx update's
# reader and the setup program take it.
function New-FolderZip([string]$Folder, [string]$Zip) {
    Add-Type -AssemblyName System.IO.Compression, System.IO.Compression.FileSystem
    $root = (Resolve-Path -LiteralPath $Folder).Path.TrimEnd('\') + '\'
    $stream = [IO.File]::Open($Zip, [IO.FileMode]::CreateNew)
    try {
        $archive = New-Object IO.Compression.ZipArchive($stream, [IO.Compression.ZipArchiveMode]::Create)
        try {
            $files = Get-ChildItem -LiteralPath $root -Recurse -File -Force | Sort-Object FullName
            foreach ($file in $files) {
                if ($file.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw "$($file.FullName) is a link." }
                $name = $file.FullName.Substring($root.Length).Replace('\', '/')
                [IO.Compression.ZipFileExtensions]::CreateEntryFromFile($archive, $file.FullName, $name,
                    [IO.Compression.CompressionLevel]::Optimal) | Out-Null
            }
        } finally {
            $archive.Dispose()
        }
    } finally {
        $stream.Dispose()
    }
}
