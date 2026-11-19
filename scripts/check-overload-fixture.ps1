# Verify the fixture with real Git worktrees and the C# compiler, independently of Crosscut.
$ErrorActionPreference = 'Stop'
$fixture = Join-Path (Split-Path -Parent $PSScriptRoot) 'tests/fixtures/overload'
$parent = [IO.Path]::GetFullPath([IO.Path]::GetTempPath())
$leaf = 'crosscut-overload-' + [Guid]::NewGuid().ToString('N')
$scratch = Join-Path $parent $leaf
$base = Join-Path $scratch 'base'
$sibling = Join-Path $scratch 'sibling'

function Invoke-Git([string[]]$Arguments) {
    & git @Arguments
    if ($LASTEXITCODE -ne 0) { throw "git $Arguments failed." }
}

function Assert-Target([string]$Checkout, [string]$Expected) {
    $project = Join-Path $Checkout 'Probe.csproj'
    $output = @(dotnet run --project $project --configuration Release)
    if ($LASTEXITCODE -ne 0 -or $output.Count -eq 0 -or $output[-1] -cne $Expected) {
        throw "Expected $Expected in $Checkout. Compiler output: $($output -join [Environment]::NewLine)"
    }
    Write-Output "$Checkout resolved to $Expected"
}

New-Item -ItemType Directory -Path $scratch | Out-Null
try {
    Copy-Item -LiteralPath (Join-Path $fixture 'baseline') -Destination $base -Recurse
    Invoke-Git @('-C', $base, 'init', '--quiet')
    Invoke-Git @('-C', $base, 'config', '--local', 'core.autocrlf', 'false')
    Invoke-Git @('-C', $base, 'add', '--', 'Caller.cs', 'Overloads.cs', 'Probe.csproj')
    Invoke-Git @('-C', $base, '-c', 'user.name=Crosscut fixture', '-c', 'user.email=fixture@localhost',
        '-c', 'commit.gpgSign=false', 'commit', '--quiet', '-m', 'Fixture baseline')
    Invoke-Git @('-C', $base, 'worktree', 'add', '--quiet', '--detach', $sibling, 'HEAD')

    $newFile = Join-Path $sibling 'IntegerOverload.cs'
    Copy-Item -LiteralPath (Join-Path $fixture 'change/IntegerOverload.cs') -Destination $newFile
    $baseCaller = Get-FileHash -LiteralPath (Join-Path $base 'Caller.cs')
    $siblingCaller = Get-FileHash -LiteralPath (Join-Path $sibling 'Caller.cs')
    if ($baseCaller.Hash -ne $siblingCaller.Hash) { throw 'Caller bytes differ between checkouts.' }
    Assert-Target $base 'long'
    Assert-Target $sibling 'int'
    Invoke-Git @('-C', $sibling, 'add', '--', 'IntegerOverload.cs')
    Assert-Target $sibling 'int'
    Remove-Item -LiteralPath $newFile
    Assert-Target $sibling 'long'
}
finally {
    $resolved = (Resolve-Path -LiteralPath $scratch).ProviderPath
    $expected = [IO.Path]::GetFullPath((Join-Path $parent $leaf))
    if ($resolved -ne $expected) { throw "Unexpected fixture cleanup path: $resolved" }
    Remove-Item -LiteralPath $resolved -Recurse -Force
}
