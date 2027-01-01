param(
    [string]$GradleTask = '',
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$GradleArgs
)

$ErrorActionPreference = 'Stop'

if (-not $GradleTask) {
    Write-Error '用法: android-gradle.ps1 <GradleTask> [gradle args...]'
    exit 1
}

function Resolve-JavaHome {
    $candidates = @(
        $env:JAVA_HOME,
        (Join-Path $env:LOCALAPPDATA 'Programs\Android Studio\jbr'),
        'C:\Program Files\Android\Android Studio\jbr'
    )
    foreach ($candidate in $candidates) {
        if (-not $candidate) { continue }
        $java = Join-Path $candidate 'bin\java.exe'
        if (-not (Test-Path -LiteralPath $java -PathType Leaf)) { continue }
        $previous = $ErrorActionPreference
        $ErrorActionPreference = 'Continue'
        try {
            $line = (& $java -version 2>&1) -join "`n"
            if ($LASTEXITCODE -ne 0) { continue }
        } finally {
            $ErrorActionPreference = $previous
        }
        $major = 0
        if ($line -match 'version "(\d+)(?:\.|")') {
            $major = [int]$Matches[1]
        }
        if ($major -ge 17 -and $major -le 23) {
            return $candidate
        }
    }
    return $null
}

$env:JAVA_HOME = Resolve-JavaHome
if (-not $env:JAVA_HOME) {
    throw '未找到兼容的 JDK (17-23), 请设置 JAVA_HOME'
}

if (-not $env:ANDROID_HOME) {
    $sdkRoot = Join-Path $env:LOCALAPPDATA 'Android\Sdk'
    if (Test-Path $sdkRoot) {
        $env:ANDROID_HOME = $sdkRoot
    }
}
if (-not $env:ANDROID_HOME -or -not (Test-Path $env:ANDROID_HOME)) {
    throw 'ANDROID_HOME 未设置, 且未在默认位置找到 Android SDK'
}

Set-Location (Join-Path $PSScriptRoot '..\android')
.\gradlew.bat $GradleTask @GradleArgs
