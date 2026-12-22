# Windows release package: console entry + windowless entry + docs + checksums.
#
# Usage:
#   powershell -ExecutionPolicy Bypass -File packaging\package-windows.ps1
#
# Output: dist\pin-tool-<version>-windows-x64.zip（与 Linux 绿色包同目录，文件名区分平台）

$ErrorActionPreference = 'Stop'
# rsproxy does not need the local proxy; avoid cargo picking a stale 127.0.0.1 proxy.
$env:NO_PROXY = 'rsproxy.cn'
$env:no_proxy = 'rsproxy.cn'

# A fresh PowerShell may not have inherited rustup's user environment yet.
$rustup_candidates = @((Join-Path $env:USERPROFILE '.rustup'))
$cargo_candidates = @((Join-Path $env:USERPROFILE '.cargo'))
# 老开发机把工具链放在 D:\sdk\rust；但只有该盘存在时才探测，
# 否则 PowerShell 的 Test-Path 会对不存在的盘符抛 DriveNotFound。
if (Test-Path 'D:\') {
    $rustup_candidates = @('D:\sdk\rust\rustup') + $rustup_candidates
    $cargo_candidates = @('D:\sdk\rust\cargo') + $cargo_candidates
}
if (-not $env:RUSTUP_HOME) {
    foreach ($dir in $rustup_candidates) {
        if (Test-Path $dir) { $env:RUSTUP_HOME = $dir; break }
    }
}
if (-not $env:CARGO_HOME) {
    foreach ($dir in $cargo_candidates) {
        if (Test-Path (Join-Path $dir 'bin\cargo.exe')) { $env:CARGO_HOME = $dir; break }
    }
}
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    $candidates = @()
    if ($env:CARGO_HOME) { $candidates += (Join-Path $env:CARGO_HOME 'bin') }
    if (Test-Path 'D:\') { $candidates += 'D:\sdk\rust\cargo\bin' }
    $candidates += (Join-Path $env:USERPROFILE '.cargo\bin')
    foreach ($dir in $candidates) {
        if (Test-Path (Join-Path $dir 'cargo.exe')) {
            $env:Path = "$dir;$env:Path"
            break
        }
    }
}

$root = Split-Path -Parent $PSScriptRoot
Push-Location $root
try {
    cargo build --release --features windows-gui
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed ($LASTEXITCODE)" }

    $versionLine = Select-String -Path (Join-Path $root 'Cargo.toml') -Pattern '^version = "(.+)"' |
        Select-Object -First 1
    if (-not $versionLine) { throw 'cannot determine version from Cargo.toml' }
    $version = $versionLine.Matches[0].Groups[1].Value

    $stage = Join-Path $root 'target\package-windows-x64'
    Remove-Item -Recurse -Force $stage -ErrorAction SilentlyContinue
    New-Item -ItemType Directory -Force $stage | Out-Null

    Copy-Item (Join-Path $root 'target\release\pin-tool.exe') $stage
    Copy-Item (Join-Path $root 'target\release\pin-toolw.exe') $stage
    # 所有平台的发布包都带同一份精简手册；缺文件或空文件时直接让打包失败。
    $manual = Join-Path $root 'packaging\USER-MANUAL.txt'
    if (-not (Test-Path -LiteralPath $manual -PathType Leaf)) { throw "缺少用户手册：$manual" }
    if ((Get-Item -LiteralPath $manual).Length -eq 0) { throw "用户手册为空：$manual" }
    Copy-Item -LiteralPath $manual -Destination (Join-Path $stage 'USER-MANUAL.txt')
    Copy-Item (Join-Path $root 'packaging\USAGE-Windows.txt') (Join-Path $stage 'README-Windows.txt')

    # 安装目录不再带版本号，版本必须是 README 第一行，便于安装校验直接读取。
    $readme = Join-Path $stage 'README-Windows.txt'
    $lines = @(Get-Content $readme -Encoding UTF8)
    if ($lines.Count -gt 0) {
        $label = [char]0x7248 + [char]0x672C + [char]0xFF1A   # 版本：
        $lines = @(($label + $version)) + $lines
        # PS 5.1 的 `Set-Content -Encoding UTF8` 会写入 BOM，包内 README 首行
        # 会变成 `EF BB BF` 前缀（工具里按行解析时多出一个不可见字符）。
        # 显式用无 BOM 的 UTF8 写回，并保持原来的 CRLF 行尾与结尾换行。
        [IO.File]::WriteAllText(
            $readme,
            (($lines -join "`r`n") + "`r`n"),
            (New-Object System.Text.UTF8Encoding($false))
        )
    }
    $license = Join-Path (Split-Path -Parent $root) 'LICENSE'
    if (Test-Path $license) {
        Copy-Item $license $stage
    } else {
        Write-Warning "LICENSE not found at $license"
    }

    $hashes = foreach ($name in @('pin-tool.exe', 'pin-toolw.exe')) {
        $hash = (Get-FileHash (Join-Path $stage $name) -Algorithm SHA256).Hash.ToLower()
        "$hash  $name"
    }
    Set-Content -Path (Join-Path $stage 'SHA256.txt') -Value $hashes -Encoding Ascii

    # 发布包统一放 dist\（target\ 会被 cargo clean 清掉）；文件名带平台后缀区分环境。
    $dist = Join-Path $root 'dist'
    New-Item -ItemType Directory -Force $dist | Out-Null
    $zip = Join-Path $dist "pin-tool-$version-windows-x64.zip"
    Remove-Item $zip -ErrorAction SilentlyContinue
    # 用 .NET 的 ZipFile 直接压目录（一次系统调用，不走 PS 对象管道）。
    # 为什么不用 7z：`-mx=9` 实心压缩能把两个 exe 的跨文件冗余消掉（12.3 → 3.9 MB），
    # 但单次打包要多花十几秒；这里更要打包快，deflate 逐文件压缩约 5 MB 也够用。
    # 为什么不用 Compress-Archive：它按对象逐个写条目，同样内容要慢一个数量级。
    # 包内平铺（includeBaseDirectory = $false），与旧 7z 包的目录结构保持一致。
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    [IO.Compression.ZipFile]::CreateFromDirectory(
        $stage,
        $zip,
        [IO.Compression.CompressionLevel]::Optimal,
        $false
    )
    Remove-Item -Recurse -Force $stage -ErrorAction SilentlyContinue
    Write-Output $zip
}
finally {
    Pop-Location
}
