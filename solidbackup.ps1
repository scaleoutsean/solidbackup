#!/usr/bin/env pwsh

# Original author: @scaleoutSean
#
# Copyright (c) 2026. All Rights Reserved.
#
# Licensed under the Apache License, Version 2.0 (the "License"); you may
# not use this file except in compliance with the License. You may obtain
# a copy of the License at
#
# http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

$ErrorActionPreference = "Stop"

Import-Module SolidFire.Core
Import-Module Logging

$global:configfile = Import-PowerShellDataFile -Path config/config.psd1
$global:Job        = $null

# Which FS are OK for file-based backup
$FsTypeOk = @("ext2","ext3","ext4","xfs")
# Where to mount Target (Clone) volumes for File backup
$MountRoot= "/mnt/"
$AnsibleDir = Join-Path $PSScriptRoot 'ansible'

# SolidFire credentials are read from config.psd1 here; replace with other mechanism if you don't want to have them hard-coded in config.psd1
[SolidFire.Core.Objects.SFConnection]$prod = (Connect-SFCluster $configfile.Backends.prod.mvip -username $configfile.Backends.prod.username -password $configfile.Backends.prod.password)

$SfCluster  = Get-SFClusterInfo
$SfClusterId= $SfCluster.UniqueID
$SfSvip     = $sfcluster.Svip

function GetSbIscsiIqn {
    Param (
        [Parameter(Mandatory=$true)][array]$j
    )
    [array]$result = @()
    Start-Sleep 1

    try { $TgtName = (Get-SFVolume -VolumeId $j.TgtId -SFConnection $prod).Name
        if ([string]::IsNullOrWhiteSpace($TgtName)) {
            throw "SolidFire returned no volume name"
        }
        Write-Log -Level DEBUG -Message "Volume Name for TgtId {0} is {1}" -Arguments $j.TgtId, $TgtName
        [string]$TgtIqn = "iqn.2010-01.com.solidfire:" + $SfClusterId + "." + $TgtName + "." + $j.TgtId
        Write-Log -Level DEBUG -Message "Device Name for TgtId {0} is {1}" -Arguments $j.TgtId, $TgtIqn
    } catch {
        throw "Cannot resolve iSCSI target for volume $($j.TgtId): $_"
    }
    $TgtDevByPath = "/dev/disk/by-path/ip-" + $SfSvip + ":3260-iscsi-" + $TgtIqn + "-lun-0"
    Write-Log -Level DEBUG -Message "Target Device by Path w/o Partition: {0}" -Arguments $TgtDevByPath
    Write-Log -Level DEBUG -Message "Target Iqn: {0}" -Arguments $TgtIqn
    $result = @( $TgtName, $TgtIqn, $TgtDevByPath)
    return $result
}

function ConnectSbIscsiDevice {
    Param (
         [Parameter(Mandatory=$true, Position=0)]
         [int64]$TgtId,
         [Parameter(Mandatory=$true, Position=1)]
         [string]$TgtIqn
    )

    Write-Log -Level INFO -Message "Connecting to TgtId {0}" -Arguments $TgtId
    $SbIscsiParams   = [PSCustomObject]@{
            login  = $true
            target = $TgtIqn
    }
    $IscsiLoginFile = Join-Path $AnsibleDir "01-iscsi-login-$TgtId.json"
    $SbIscsiParams | ConvertTo-JSON | Out-File -LiteralPath $IscsiLoginFile

    Write-Log -Level INFO -Message "Running Ansible to log in to IQN {0}" -Arguments $TgtIqn
    ansible-playbook (Join-Path $AnsibleDir '01-iscsi-login.yaml') --extra-vars "@$IscsiLoginFile"
    if ($LASTEXITCODE -ne 0) {
        throw "Ansible iSCSI login failed for volume $TgtId (exit $LASTEXITCODE)"
    }
}

function NewSbFsMount {
    Param (
         [Parameter(Mandatory=$true, Position=0)]
         [int64]$SrcId,
         [Parameter(Mandatory=$true, Position=1)]
         [int64]$TgtId,
         [Parameter(Mandatory=$true, Position=2)]
         [ValidateRange(0, [int]::MaxValue)][int64]$Part,
         [Parameter(Mandatory=$true, Position=3)]
         [string]$FsType,
         [Parameter(Mandatory=$true, Position=4)]
         [string]$TgtIqn,
         [Parameter(Mandatory=$true, Position=5)]
         [string]$TgtDevByPath
    )

    Write-Log -Level DEBUG -Message "Device by Path w/o Partition: {0}" -Arguments $TgtDevByPath
    if ($Part -gt 0) {
        $TgtDevByPath = $TgtDevByPath + "-part" + $Part
    }
    Write-Log -Level INFO -Message "Mount: Disk-by-Path: {0}, Target Id: {1}, Partition: {2}, FS: {3}" -Arguments $TgtDevByPath, $TgtId, $Part, $FsType
    if ($FsTypeOk -contains $FsType) {
        Write-Log -Level INFO -Message "Supported filesystem type {0} specified" -Arguments $FsType
        $MountPath = $MountRoot + [String]$SrcId
        $FsMountParams  = [PSCustomObject]@{
            opts  = 'ro'
            state = 'mounted'
            src   = $TgtDevByPath
            fstype= $FsType
            path  = $MountPath
        }
        $PosixMountFile = Join-Path $AnsibleDir "02-posix-mount-$SrcId.json"
        $FsMountParams | ConvertTo-JSON | Out-File -LiteralPath $PosixMountFile
        ansible-playbook (Join-Path $AnsibleDir '02-fs-mount.yaml') --extra-vars "@$PosixMountFile"
        if ($LASTEXITCODE -ne 0) {
            throw "Ansible mount failed for volume $TgtId (exit $LASTEXITCODE)"
        }
    } else {
        Write-Log -Level WARNING -Message "Skipping Mount Attempt: unknown or unsupported filesystem type {0} specified for TgtId {1}" -Arguments $FsType, $TgtId
        Write-Error -Message "Unknown or unsupported filesystem type specified for TgtId:" $TgtId
    }
}

function NewSbBackupConfig {
    Set-Content -LiteralPath ./rustic-backup.sh -Value @('#!/bin/bash', 'set -euo pipefail')
    Set-Content -LiteralPath ./backup.txt -Value '' -NoNewline
}

function ConvertToSbBashLiteral {
    param ([string]$Value)
    return "'" + $Value.Replace("'", "'\''") + "'"
}

function NewSbBackupCommand {
    Param (
         [Parameter(Mandatory=$true, Position=0)]
         [int64]$SrcId,
         [Parameter(Mandatory=$true, Position=1)]
         [int64]$TgtId,
         [Parameter(Mandatory=$true, Position=2)]
         [int]$Part,
         [Parameter(Mandatory=$true, Position=3)]
         [string]$TgtIqn,
         [Parameter(Mandatory=$true, Position=4)]
         [string]$TgtDevByPath,
         [Parameter(Mandatory=$true, Position=5)]
         [string]$BkpType
    )
    $backup = "rustic backup --json --tag src-id-$SrcId --tag tgt-id-$TgtId"
    if ($BkpType -eq "image") {
        $device = ConvertToSbBashLiteral $TgtDevByPath
        $filename = ConvertToSbBashLiteral ($TgtIqn.Split(":", 2)[1] + ".gz")
        $bkpcmd = "sudo dd if=$device bs=256kB status=none | gzip | $backup --stdin-filename $filename -"
    } elseif ($BkpType -eq "file") {
        $path = ConvertToSbBashLiteral (Join-Path $MountRoot $SrcId)
        $bkpcmd = "$backup --glob '!lost+found' -- $path"
    } else {
        Write-Error -Message "Unknown backup type specified: $BkpType"
    }
    Add-Content -LiteralPath ./rustic-backup.sh -Value $bkpcmd
    Add-Content -LiteralPath ./backup.txt -Value $bkpcmd
}

function GetSbConfig {
    [array]$BkpJobList = @()
    foreach ($ns in $configfile.Namespaces.Keys) {
        foreach ($app in $configfile.Namespaces.$ns.Keys) {
            [int64]$SrcId      = ($configfile.Namespaces.$ns.$app['SrcId'])
            [int64]$TgtId      = ($configfile.Namespaces.$ns.$app['TgtId'])
            [int]$Part         = ($configfile.Namespaces.$ns.$app['Part'])
            [string]$FsType    = ($configfile.Namespaces.$ns.$app['FsType'])
            [string]$BkpType   = ($configfile.Namespaces.$ns.$app['BkpType'])
            $BkpJob    = [ordered]@{
                'Ns'           = $ns
                'App'          = $app
                'SrcId'        = $SrcId
                'TgtId'        = $TgtId
                'Part'         = $Part
                'FsType'       = $FsType
                'BkpType'      = $BkpType
            }
            $Job = New-Object -TypeName psobject -Property $BkpJob
            $BkpJobList += $Job
        }
    }
    return $BkpJobList
}

$Job = GetSbConfig

Clear-Host
NewSbBackupConfig
foreach ($j in $Job) {
    Write-Host "NEW VOLUME PAIR: Working on Source and Target (clone) volumes:" $j.SrcId, $j.TgtId -ForegroundColor Black -BackgroundColor DarkRed
    Write-Host "Step 1: get Target (clone) Volume Name and Iqn for Volume Id" $j.TgtId -ForegroundColor Green 
    Start-Sleep 1
    $result = GetSbIscsiIqn $j
    $j | Add-Member -NotePropertyMembers @{ TgtName= $result[0]; TgtIqn = [string]$result[1]; TgtDevByPath = [string]$result[2] }
    Write-Host "Step 2: get iSCSI connection parameters for Target (clone) Volume Id" $j.TgtId -ForegroundColor Green
    Start-Sleep 1
    ConnectSbIscsiDevice -TgtId $j.TgtId -TgtIqn $j.TgtIqn
    Write-Host "Step 3: Mount FS for Target (clone) Volume Id" $j.TgtId -ForegroundColor Green
    if ($j.BkpType -eq "image") {
        Write-Host "Image type specified - skipping FS mount for" $j.SrcId, $j.TgtId
    } else {
        NewSbFsMount -SrcId $j.SrcId -TgtId $j.TgtId -Part $j.Part -FsType $j.FsType -TgtIqn $j.TgtIqn -TgtDevByPath $j.TgtDevByPath
    }
    Write-Host "Step 4: write out individual backup job commands" -ForegroundColor Green 
    Start-Sleep 1
    NewSbBackupCommand -SrcId $j.SrcId -TgtId $j.TgtId -Part $j.Part -TgtIqn $j.TgtIqn -TgtDevByPath $j.TgtDevByPath -BkpType $j.BkpType
}
