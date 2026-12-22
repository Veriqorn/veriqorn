[CmdletBinding()]
param(
  [string]$TargetTriple = "x86_64-unknown-linux-musl",
  [string]$OutputPath = "THIRD-PARTY-NOTICES.txt"
)

$ErrorActionPreference = "Stop"
$previousLocation = Get-Location
Set-Location -LiteralPath $PSScriptRoot

try {
  $metadataLines = & cargo metadata --format-version 1 --filter-platform $TargetTriple --locked --offline
  if ($LASTEXITCODE -ne 0) {
    throw "cargo metadata failed for target $TargetTriple"
  }

  $metadata = ($metadataLines -join "`n") | ConvertFrom-Json
  $packages = @(
    $metadata.packages |
      Where-Object { $_.source -like "registry+*" } |
      Sort-Object name, version
  )
  if ($packages.Count -eq 0) {
    throw "No registry dependencies resolved for target $TargetTriple"
  }

  $sections = [System.Collections.Generic.List[string]]::new()
  $sections.Add("Third-party notices for veriqorn-rust-runs-reader and veriqorn-server")
  $sections.Add("Target: $TargetTriple")
  $sections.Add("Generated from the offline Cargo.lock dependency graph. This is a source-level draft; compare it with the final image SBOM before release.")
  $sections.Add("Local Veriqorn code and its license are not included in this dependency inventory.")
  $sections.Add("")

  $missing = [System.Collections.Generic.List[string]]::new()
  foreach ($package in $packages) {
    $packageDirectory = Split-Path -Parent $package.manifest_path
    $noticeFiles = @(
      Get-ChildItem -LiteralPath $packageDirectory -File |
        Where-Object { $_.Name -match '^(LICENSE|LICENCE|COPYING|NOTICE)([-_.].*)?$' } |
        Sort-Object Name
    )
    $licenseFiles = @($noticeFiles | Where-Object { $_.Name -notmatch '^NOTICE' })
    if ([string]::IsNullOrWhiteSpace($package.license) -or $licenseFiles.Count -eq 0) {
      $missing.Add("$($package.name) $($package.version)")
    }

    $sections.Add("================================================================")
    $sections.Add("Package: $($package.name) $($package.version)")
    $sections.Add("License expression: $($package.license)")
    if ($package.repository) {
      $sections.Add("Repository: $($package.repository)")
    }
    $sections.Add("")

    foreach ($file in $noticeFiles) {
      $sections.Add("----- BEGIN $($file.Name) -----")
      $sections.Add([System.IO.File]::ReadAllText($file.FullName))
      $sections.Add("----- END $($file.Name) -----")
      $sections.Add("")
    }
  }

  # Files of others that veriqorn-server embeds are not Cargo packages.
  $sections.Add("================================================================")
  $sections.Add("Embedded files: Playwright Trace Viewer (veriqorn-server only)")
  $sections.Add("")
  $viewerNotices = Join-Path $PSScriptRoot "src/server/domains/trace_viewer/LICENSES.txt"
  $sections.Add([System.IO.File]::ReadAllText($viewerNotices))

  if ($missing.Count -gt 0) {
    $sections.Insert(4, "Packages requiring manual license-text review: $($missing -join ', ')")
  }

  $rustRoot = [System.IO.Path]::GetFullPath($PSScriptRoot) + [System.IO.Path]::DirectorySeparatorChar
  $outputFile = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot $OutputPath))
  if (-not $outputFile.StartsWith($rustRoot, [System.StringComparison]::OrdinalIgnoreCase)) {
    throw "OutputPath must stay inside backend-rust"
  }
  # License files come with trailing spaces and mixed line endings, which
  # "git diff --check" reports.
  $content = [regex]::Replace([string]::Join("`n", $sections), "[ \t\r]+(?=\n|\z)", "")
  [System.IO.File]::WriteAllText($outputFile, $content, [System.Text.UTF8Encoding]::new($false))
  "packages=$($packages.Count)"
  "missing_license_text_or_expression=$($missing.Count)"
  "output=$outputFile"
} finally {
  Set-Location -LiteralPath $previousLocation
}
