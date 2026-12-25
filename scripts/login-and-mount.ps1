#!/usr/bin/env pwsh

# Original author: @scaleoutSean
#
# Copyright (c) 2021 NetApp, Inc. All Rights Reserved.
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
$ansibleDir = Join-Path (Split-Path -Parent $PSScriptRoot) 'ansible'

foreach ($job in (Get-ChildItem -LiteralPath $ansibleDir -Filter '01-iscsi-login-*.json' -File)) {
    ansible-playbook (Join-Path $ansibleDir '01-iscsi-login.yaml') --extra-vars "@$($job.FullName)" --extra-vars 'login=yes'
    if ($LASTEXITCODE -ne 0) {
        throw "Ansible iSCSI login failed for $($job.Name) (exit $LASTEXITCODE)"
    }
}

foreach ($job in (Get-ChildItem -LiteralPath $ansibleDir -Filter '02-posix-mount-*.json' -File)) {
    ansible-playbook (Join-Path $ansibleDir '02-fs-mount.yaml') --extra-vars "@$($job.FullName)" --extra-vars 'state=mounted'
    if ($LASTEXITCODE -ne 0) {
        throw "Ansible mount failed for $($job.Name) (exit $LASTEXITCODE)"
    }
}
