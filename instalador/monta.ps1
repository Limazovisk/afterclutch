# Compila o programa e monta `saida\AfterClutch-Instalador.exe`. Precisa do Rust e do Inno Setup 6.7.
$ErrorActionPreference = 'Stop'
$aqui = $PSScriptRoot; $raiz = Split-Path $aqui
$env:CARGO_TARGET_DIR = "$raiz\target\rel"
# Tira os caminhos deste PC de dentro do programa e embute a biblioteca do Visual C++, que pode faltar no PC dos outros.
$env:CARGO_ENCODED_RUSTFLAGS = @("--remap-path-prefix=$env:USERPROFILE=~", "--remap-path-prefix=$raiz=afterclutch", '-Ctarget-feature=+crt-static') -join [char]31
Push-Location $raiz
try { cargo build --release --offline; if ($LASTEXITCODE) { throw 'o programa nao compilou' } } finally { Pop-Location; $env:CARGO_TARGET_DIR = $null; $env:CARGO_ENCODED_RUSTFLAGS = $null }
$ff = "$raiz\target\ffmpeg"
if (-not (Test-Path "$ff\ffprobe.exe")) {
  New-Item -ItemType Directory -Force $ff | Out-Null
  & "$env:SystemRoot\System32\tar.exe" -xf "$aqui\deps\ffmpeg-9.1-essentials_build.7z" -C $ff --strip-components 2 '*/bin/ffmpeg.exe' '*/bin/ffprobe.exe'
  if ($LASTEXITCODE) { throw 'o FFmpeg nao abriu' }
}
& "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe" /Q "$aqui\AfterClutch.iss"
if ($LASTEXITCODE) { throw 'o instalador nao montou' }
Get-Item "$aqui\saida\AfterClutch-Instalador.exe" | Select-Object Name, Length
