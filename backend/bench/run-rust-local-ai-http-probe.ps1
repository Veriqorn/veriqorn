[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
$repositoryRoot = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../..'))
$rustRoot = Join-Path $repositoryRoot 'backend-rust'
$probeDirectory = Join-Path ([IO.Path]::GetTempPath()) ('veriqorn-rust-http-probe-' + [guid]::NewGuid().ToString('N'))
$srcDirectory = Join-Path $probeDirectory 'src'
$manifest = Join-Path $probeDirectory 'Cargo.toml'
$log = Join-Path $probeDirectory 'local-model-transport.log'
$null = New-Item -ItemType Directory -Path $srcDirectory
Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'rust-local-ai-http-probe.rs') -Destination (Join-Path $srcDirectory 'main.rs')
Copy-Item -LiteralPath (Join-Path $rustRoot 'Cargo.lock') -Destination (Join-Path $probeDirectory 'Cargo.lock')
$dependencies = @'
hyper = { version = '=1.11.1', features = ['client', 'http1'] }
hyper-util = { version = '=0.1.22', features = ['tokio'] }
http-body-util = '=0.1.5'

[dev-dependencies]
'@
$original = Get-Content -LiteralPath (Join-Path $rustRoot 'Cargo.toml') -Raw
[IO.File]::WriteAllText($manifest, $original.Replace('[dev-dependencies]', $dependencies))

Write-Output "Probe data: $probeDirectory"
$ErrorActionPreference = 'Continue'
& cargo run --offline --manifest-path $manifest *> $log
$cargoExit = $LASTEXITCODE
Get-Content -LiteralPath $log -Tail 25
exit $cargoExit
