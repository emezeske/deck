# Runs elevated, perhaps as another account, so the paths of the person
# installing Deck are passed in. Each step reports instead of stopping:
# another antivirus or a company policy can own one of these settings.
param(
    [Parameter(Mandatory)][string]$Deck,
    [Parameter(Mandatory)][string]$Report
)
$ErrorActionPreference = 'Stop'
$lines = @()
function Invoke-Step([string]$Name, [scriptblock]$Action) {
    try {
        & $Action
        $script:lines += "OK      $Name"
    } catch {
        $script:lines += "FAILED  $Name ($($_.Exception.Message.Trim()))"
    }
}
function Invoke-PowerSetting {
    & powercfg.exe @args
    if ($LASTEXITCODE -ne 0) { throw "powercfg $args failed" }
}
# Defender comes first: it must know the folder before programs arrive.
Invoke-Step 'Deck programs left out of Defender scans' {
    Add-MpPreference -ExclusionPath "$Deck\bin", "$Deck\updates"
}
Invoke-Step 'Deck allowed through the firewall on this network' {
    Get-NetFirewallRule -Name 'DeckHost' -ErrorAction SilentlyContinue | Remove-NetFirewallRule
    New-NetFirewallRule -Name 'DeckHost' -DisplayName 'Deck' -Direction Inbound -Action Allow `
        -Program "$Deck\bin\deck-host.exe" -RemoteAddress LocalSubnet -Profile Any | Out-Null
}
Invoke-Step 'No sleep while plugged in, even with the lid closed' {
    Invoke-PowerSetting /change standby-timeout-ac 0
    Invoke-PowerSetting /change hibernate-timeout-ac 0
    Invoke-PowerSetting /setacvalueindex SCHEME_CURRENT SUB_BUTTONS LIDACTION 0
    Invoke-PowerSetting /setactive SCHEME_CURRENT
}
Set-Content -LiteralPath $Report -Value $lines -Encoding ASCII
exit 0
