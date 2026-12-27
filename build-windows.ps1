#requires -Version 5.1
$ErrorActionPreference = "Stop"

Set-Location -LiteralPath $PSScriptRoot

Write-Host "==> [1/4] 检查 Rust 工具链..." -ForegroundColor Cyan
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    throw "未检测到 cargo，请先安装 Rust (https://rustup.rs/)"
}
$dist    = Join-Path $PSScriptRoot "dist"
$pkg     = Join-Path $dist "nexus-mcp-win64"
$zipPath = Join-Path $dist "nexus-mcp-win64.zip"
$busy = Get-Process -Name "nexus-mcp", "cloudflared" -ErrorAction SilentlyContinue | Where-Object {
    $procPath = $null
    try { $procPath = $_.Path } catch { }
    (-not $procPath) -or ($procPath -eq (Join-Path $pkg "nexus-mcp.exe")) -or ($procPath -eq (Join-Path $pkg "cloudflared.exe"))
}
if ($busy) {
    throw "nexus-mcp 或 cloudflared 正在从 dist\nexus-mcp-win64\ 运行，请先从系统托盘退出后再打包。"
}

Write-Host "==> [2/4] 运行全部单元测试 (cargo test --workspace)..." -ForegroundColor Cyan
cargo test --workspace
if ($LASTEXITCODE -ne 0) { throw "cargo test 失败（退出码 $LASTEXITCODE），请查看上方报错信息。" }

Write-Host "==> [3/4] 编译 Release 版本 (cargo build --release)..." -ForegroundColor Cyan
cargo build --release
if ($LASTEXITCODE -ne 0) { throw "cargo build 失败（退出码 $LASTEXITCODE），请查看上方报错信息。" }

Write-Host "==> [4/4] 打包便携发布包..." -ForegroundColor Cyan
New-Item -ItemType Directory -Path $pkg -Force | Out-Null
New-Item -ItemType Directory -Path (Join-Path $pkg "plugins") -Force | Out-Null

Copy-Item "target\release\nexus-mcp.exe" $pkg -Force
Copy-Item "README.md", "config.example.toml" $pkg -Force
Copy-Item "plugins\README.md" (Join-Path $pkg "plugins") -Force

if (Test-Path ".\cloudflared.exe") {
    Copy-Item ".\cloudflared.exe" $pkg -Force
    Write-Host "    已自动附带项目根目录的 cloudflared.exe" -ForegroundColor Green
} elseif (Test-Path (Join-Path $pkg "cloudflared.exe")) {
    Write-Host "    沿用发布目录中已有的 cloudflared.exe" -ForegroundColor Green
} else {
    Write-Host "    提示：未发现 cloudflared.exe，首次运行时可在桌面控制台一键下载（自动校验签名）" -ForegroundColor Yellow
}

$zipItems = @("nexus-mcp.exe", "README.md", "config.example.toml", "plugins", "cloudflared.exe") |
    ForEach-Object { Join-Path $pkg $_ } |
    Where-Object { Test-Path $_ }
if (Test-Path $zipPath) { Remove-Item $zipPath -Force }
Compress-Archive -Path $zipItems -DestinationPath $zipPath -CompressionLevel Optimal

Write-Host "`n完成！发布包已生成：$zipPath" -ForegroundColor Green
Write-Host "直接解压并双击 nexus-mcp.exe 即可打开原生桌面控制台并驻留系统托盘。" -ForegroundColor Green
