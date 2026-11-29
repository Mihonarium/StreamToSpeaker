# Removes what an earlier install put in its folder, after Setup has
# installed Stream To Speaker into the other folder the person chose. Setup
# runs it elevated, from the new install folder; nothing in the earlier
# folder is run, and the person's own files there stay.
#
# Every signed-in account that starts the app at sign-in from the earlier
# folder starts the new one instead; a desktop shortcut that still starts
# the earlier copy goes (Setup has made a new one if it was asked to);
# firewall rules for the earlier copy go; then only the files releases put
# in that folder, and the logs of the app's own Repair and of its installing
# the driver again, are deleted, by name, and the folder when it is empty.
# Where the new install's folder lies inside the earlier one, what is in it
# stays.
# When the folder, or a folder above it, is a link or junction, no file in
# it is deleted; and a file is deleted only where Windows says the opened
# file really is at its path, so that a link put in the path's place while
# this runs leads no delete to another file (this install's, for one).
#
# Prints, last:
#   earlier-install-result: removed|not-empty|left-alone|gone
#
# Keep this file ASCII (see InstallerFunctions.ps1).

param(
    [Parameter(Mandatory = $true)][string]$Folder,
    # The person's own files in that folder that have the names of files
    # releases put there (Setup recorded them when it left them alone),
    # separated by |: they stay.
    [string]$KeepFiles = ''
)

$ErrorActionPreference = 'Continue'
# Modules load only from Windows PowerShell's own folder: the inherited
# module path starts with the profile of the user who approved the
# elevation, where that user's own programs could put a module.
$env:PSModulePath = Join-Path $PSHOME 'Modules'
$line = 'earlier-install-result: left-alone'
try {
    . ([ScriptBlock]::Create([IO.File]::ReadAllText((Join-Path $PSScriptRoot 'InstallerFunctions.ps1'))))
    $StsLogPrefix = '[earlier-install] '
    $newFolder = Split-Path -Parent $PSScriptRoot
    $newExe = Join-Path $newFolder $StsExeName
    $old = $Folder.TrimEnd('\')
    # The same folder written another way (a short 8.3 name, a junction) is
    # this install's: nothing of it is moved or removed.
    if ((Get-EarlierFolderPlace -Folder $old -InstallDir $newFolder) -eq 'same') {
        Write-Step "$old is this install's folder; nothing to remove."
        $line = 'earlier-install-result: gone'
    } else {
        $null = Move-SignInEntries -FromFolder $old -ToExe $newExe
        $null = Remove-ShortcutsInto -Links @(Get-EarlierShortcuts) -Folder $old -Except $newFolder
        $null = Remove-AppFirewallRules (Join-Path $old $StsExeName) -OnlyForProgram
        $r = Remove-EarlierInstall -Folder $old -Keep $newFolder -KeepFiles @($KeepFiles.Split('|') | Where-Object { $_ })
        $line = "earlier-install-result: $($r.Result)"
    }
} catch {
    Write-Host "Remove-EarlierInstall failed: $($_.Exception.Message)"
}
Write-Host $line
exit 0
