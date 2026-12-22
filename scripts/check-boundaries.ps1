# Validate local edges as declared, even when the dependency is renamed or optional.
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$manifest = Join-Path $root 'Cargo.toml'
$output = cargo metadata --manifest-path $manifest --format-version 1 --no-deps --locked
if ($LASTEXITCODE -ne 0) { throw 'Cargo metadata failed.' }
$metadata = ($output -join [Environment]::NewLine) | ConvertFrom-Json

$contracts = 'crosscut-contracts'
$protocol = 'crosscut-protocol'
$mcp = 'crosscut-mcp'
$service = 'crosscut-service'
$lsp = 'crosscut-lsp'
$plugins = @('crosscut-lang-csharp', 'crosscut-lang-typescript', 'crosscut-lang-go', 'crosscut-lang-markdown', 'crosscut-lang-cpp')
$adapters = @('crosscut-sqlite', 'crosscut-graph-tree-sitter', 'crosscut-host', $lsp)
$allowed = @{
    'crosscut' = @($protocol, $mcp)
    'crosscutd' = @($contracts, $protocol, $mcp, $service) + $adapters + $plugins
    'crosscut-contracts' = @()
    'crosscut-protocol' = @($contracts)
    'crosscut-mcp' = @($protocol)
    'crosscut-service' = @($contracts)
}
foreach ($name in $adapters) { $allowed[$name] = @($contracts) }
foreach ($name in $plugins) { $allowed[$name] = @($contracts, $lsp) }

$packages = @($metadata.packages | Where-Object { $metadata.workspace_members -contains $_.id })
$byDirectory = @{}
$errors = @()
foreach ($pkg in $packages) {
    $directory = [IO.Path]::GetFullPath((Split-Path -Parent $pkg.manifest_path))
    $byDirectory[$directory] = $pkg.name
    if (!$allowed.ContainsKey($pkg.name)) { $errors += "Assign an architecture owner to '$($pkg.name)'." }
}
foreach ($name in $allowed.Keys) {
    if ($packages.name -notcontains $name) { $errors += "Expected workspace member '$name' is missing." }
}
foreach ($pkg in $packages) {
    foreach ($dep in $pkg.dependencies) {
        if (!$dep.path) { continue }
        $directory = [IO.Path]::GetFullPath($dep.path)
        $target = $byDirectory[$directory]
        if (!$target) {
            # Vendored grammar crates live outside the workspace, and only a plugin parses.
            $vendored = (Join-Path $root 'third_party') + [IO.Path]::DirectorySeparatorChar
            if ($directory.StartsWith($vendored, [StringComparison]::OrdinalIgnoreCase)) {
                if ($plugins -notcontains $pkg.name) {
                    $errors += "Only a plugin may depend on the vendored crate '$directory': $($pkg.name)"
                }
                continue
            }
            $prefix = $root + [IO.Path]::DirectorySeparatorChar
            if ($directory.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)) {
                $errors += "Local crate '$directory' needs a workspace owner."
            }
            continue
        }
        if ($allowed[$pkg.name] -notcontains $target) {
            $errors += "Disallowed Cargo dependency: $($pkg.name) -> $target"
        }
    }
}
if ($errors.Count) { throw ($errors -join [Environment]::NewLine) }
Write-Output "Architecture check passed for $($packages.Count) workspace packages."
