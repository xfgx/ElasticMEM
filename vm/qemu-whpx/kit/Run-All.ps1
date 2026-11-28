# Полная проверка одной командой: предварительные проверки -> гость в QEMU с пейджером -> ожидание загрузки ->
# замер пейджера -> Gate 0 по памяти гостя -> один zip-отчёт на рабочем столе. В отчёт попадают только
# счётчики, журналы набора и агрегаты em-pagestat — ни содержимого памяти, ни файлов гостя.
#   -PreflightOnly : только проверить окружение и показать, что будет сделано
#   -Vhdx          : диск гостя (иначе — выбор из ВМ Hyper-V)
#   -Rdp           : ваш .rdp для окна приложения (иначе окно не открывается автоматически)
#   -Minutes       : сколько минут мерить пейджер, пока вы пользуетесь приложением (по умолчанию 10)
#   -Mode          : pager (по умолчанию) или plain — тот же гость без пейджера, для сравнения, если гость падает
#   -View          : app — только окно браузера Edge из гостя (RemoteApp, QEMU без своего окна); desktop — весь
#                    рабочий стол гостя (mstsc) и окно QEMU. Без параметра — вопрос перед запуском
param([switch]$PreflightOnly, [string]$Vhdx, [string]$Rdp, [int]$Minutes = 10, [int]$MemoryMiB = 0, [int]$BootTimeoutMin = 15, [ValidateSet('pager', 'plain')][string]$Mode = 'pager', [ValidateSet('', 'app', 'desktop')][string]$View = '')
. (Join-Path $PSScriptRoot 'scripts\Common.ps1')
$ErrorActionPreference = 'Continue'
$runStart = Get-Date
$guestRun = $false
$stamp = '{0:yyyyMMdd-HHmm}' -f (Get-Date)
$rep = Join-Path $Work "report-$stamp"
New-Item -ItemType Directory -Force $rep | Out-Null
$env:EM_REPORT_DIR = $rep
$log = Join-Path $rep 'run-all.txt'
function Say([string]$s) { Write-Host $s; Add-Content -Path $log -Value ("{0:HH:mm:ss} {1}" -f (Get-Date), $s) -Encoding UTF8 }
# Настоящая проверка RDP: QEMU (slirp) принимает TCP-соединение на проброшенном порту ещё до загрузки гостя,
# поэтому ждём ответ сервера RDP на запрос X.224 Connection Request.
function Test-Rdp([int]$port = 13389) {
  try {
    $c = New-Object Net.Sockets.TcpClient
    $c.ReceiveTimeout = 3000
    $c.Connect('127.0.0.1', $port)
    $s = $c.GetStream()
    $req = [byte[]](3, 0, 0, 19, 14, 224, 0, 0, 0, 0, 0, 1, 0, 8, 0, 3, 0, 0, 0)
    $s.Write($req, 0, $req.Length)
    $buf = New-Object byte[] 64
    $n = $s.Read($buf, 0, 64)
    $c.Close()
    return ($n -ge 4 -and $buf[0] -eq 3)
  } catch { return $false }
}
function Finish([string]$why) {
  $qe = if (-not $guestRun) { '' } else { (Get-Content (Join-Path $Work 'qemu-err.txt') -Raw -ErrorAction SilentlyContinue) + (Get-Content (Join-Path $Work 'qemu-out.txt') -Raw -ErrorAction SilentlyContinue) }
  if ("$qe" -match 'failed to decode instruction|decoder failed') { Say 'ДИАГНОЗ: QEMU получил exit по памяти гостя как MMIO и не смог эмулировать инструкцию (failed to decode instruction) — признак ошибки пейджера' }
  if ("$qe" -match 'Unexpected VP exit code 4') { Say 'ДИАГНОЗ: гость аварийно остановился (тройной сбой после синего экрана). Сравните с запуском без пейджера: Run-All.ps1 -Mode plain' }
  if ("$qe" -match 'Unimplemented handler') { Say 'ДИАГНОЗ: QEMU получил обращение гостя к памяти как к устройству (Unimplemented handler) — признак ошибки пейджера' }
  # журнал пейджера и вывод QEMU — только если гость запускался в этом прогоне (иначе это прошлый запуск)
  $pl = if ($guestRun) { Get-Content (Join-Path $Work 'em-pager.log') -Raw -ErrorAction SilentlyContinue } else { '' }
  if ("$pl" -match 'FATAL') { Say 'ДИАГНОЗ: пейджер остановил QEMU (FATAL в em-pager.log), чтобы не испортить память гостя' }
  foreach ($ln in @(("$pl" -split "`n") | Where-Object { $_ -match '^EM_PAGER (CRASH|PANIC)' } | Select-Object -First 3)) { Say "ДИАГНОЗ: $($ln.Trim())" }
  # Падение процесса QEMU по журналу Windows (событие 1000 «Application Error»): код исключения, модуль, смещение
  try {
    $ev = @(Get-WinEvent -FilterHashtable @{ LogName = 'Application'; Id = 1000; StartTime = $runStart } -ErrorAction Stop |
      Where-Object { "$($_.Properties[0].Value)" -like 'qemu-system-x86_64*' } | Select-Object -First 3)
    if ($ev.Count) {
      $ev | ForEach-Object { "$($_.TimeCreated) $($_.Message)" } | Set-Content (Join-Path $rep 'crash-events.txt') -Encoding UTF8
      $e0 = $ev[0].Properties
      Say "ДИАГНОЗ: Windows зафиксировал падение QEMU: исключение $($e0[6].Value), модуль $($e0[3].Value), смещение $($e0[7].Value)"
    }
  } catch {}
  $tl = @(([regex]'EM_PAGER t_s=(\d+) .*? evicted_mib=([\d.]+) .*? evictions=(\d+)').Matches("$pl"))
  if ($tl.Count) {
    $lt = $tl[$tl.Count - 1]
    if ([int]$lt.Groups[3].Value -eq 0) { Say "ДИАГНОЗ: к $($lt.Groups[1].Value)-й секунде пейджер ещё ничего не вытеснил (только снимал отображение холодных кластеров у гостя)" }
    else { Say "Пейджер к $($lt.Groups[1].Value)-й секунде: вытеснено $($lt.Groups[2].Value) МиБ, вытеснений $($lt.Groups[3].Value)" }
  }
  Say "ИТОГ: $why"
  foreach ($f in @(if ($guestRun) { 'em-pager.log', 'qemu-err.txt', 'qemu-out.txt', 'elasticvm-stats.log', 'em-presence.log' }) + 'runs.txt') { $p = Join-Path $Work $f; if (Test-Path $p) { Copy-Item $p $rep } }
  # QEMU на Windows печатает «MADVISE not available» на каждую страницу balloon (освобождает их пейджер): в отчёт — без них
  $qerr = Join-Path $rep 'qemu-err.txt'
  if ((Test-Path $qerr) -and (Get-Item $qerr).Length -gt 1MB) {
    $n = 0; $keep = Get-Content $qerr | Where-Object { if ($_ -match 'ram_block_discard') { $n++; $false } else { $true } }
    @($keep) + "($n строк ram_block_discard_range от balloon пропущено)" | Set-Content $qerr -Encoding UTF8
  }
  $desk = [Environment]::GetFolderPath('Desktop')
  if (-not $desk) { $desk = $env:USERPROFILE }
  New-Item -ItemType Directory -Force $desk | Out-Null
  $zip = Join-Path $desk "ElasticMem-report-$stamp.zip"
  Compress-Archive -Path (Join-Path $rep '*') -DestinationPath $zip -Force
  Write-Host ""
  Write-Host "Отчёт для отправки: $zip"
  exit 0
}

# ---------- предварительные проверки ----------
$os = Get-CimInstance Win32_OperatingSystem
Say "ОС: $($os.Caption) $($os.Version), RAM $([int]($os.TotalVisibleMemorySize/1MB)) ГиБ, свободно $([int]($os.FreePhysicalMemory/1MB)) ГиБ"
$admin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
Say "Администратор: $admin"
$whp = $null
try { $whp = (Get-WindowsOptionalFeature -Online -FeatureName HypervisorPlatform -ErrorAction Stop).State } catch { $whp = 'unknown (нужны права администратора)' }
Say "Платформа низкоуровневой оболочки Windows (HypervisorPlatform): $whp"
$ok = $true
if (-not (Test-Path $Qemu)) { Say "НЕТ: $Qemu — распакуйте набор целиком"; $ok = $false }
if (-not (Test-Path $Proxy)) { Say "НЕТ: $Proxy"; $ok = $false }
if ("$whp" -eq 'Disabled') { Say 'НУЖНО: включите компонент в optionalfeatures.exe («Платформа низкоуровневой оболочки Windows») и перезагрузитесь'; $ok = $false }

$vm = $null
$fw = 'uefi'
if (-not $Vhdx) {
  try {
    Import-Module Hyper-V -ErrorAction Stop
    $vms = @(Get-VM | ForEach-Object { $v = $_; Get-VMHardDiskDrive -VM $v | Select-Object -First 1 | ForEach-Object { [pscustomobject]@{ Name = $v.Name; State = "$($v.State)"; Gen = $v.Generation; MemMiB = [int]($v.MemoryStartup / 1MB); Disk = $_.Path } } })
    if (-not $vms) { Say 'ВМ Hyper-V с дисками не найдены — укажите -Vhdx'; $ok = $false }
    else {
      for ($i = 0; $i -lt $vms.Count; $i++) { Say ("  [{0}] {1} ({2}, поколение {3}, {4} МиБ): {5}" -f ($i + 1), $vms[$i].Name, $vms[$i].State, $vms[$i].Gen, $vms[$i].MemMiB, $vms[$i].Disk) }
      if (-not $PreflightOnly) {
        $n = 1
        if ($vms.Count -gt 1) {
          do { $s = Read-Host "Номер ВМ (1-$($vms.Count))" } until ([int]::TryParse($s.Trim(), [ref]$n) -and $n -ge 1 -and $n -le $vms.Count)
        }
        $vm = $vms[$n - 1]
        $Vhdx = $vm.Disk
        if ($vm.Gen -eq 1) { $fw = 'bios' }
        $snaps = @(Get-VMSnapshot -VMName $vm.Name -ErrorAction SilentlyContinue)
        if ($snaps.Count -gt 0) { Say "У ВМ есть контрольные точки ($($snaps.Count)); для QEMU будет собрана отдельная полная копия диска." }
        if ($v = Get-VM -Name $vm.Name -ErrorAction SilentlyContinue) { if ($v.AutomaticCheckpointsEnabled) { Say 'Подсказка: у ВМ включены автоматические контрольные точки — каждый запуск в Hyper-V создаёт новый .avhdx (Hyper-V: Параметры ВМ -> Контрольные точки).' } }
        if ($MemoryMiB -eq 0) { $MemoryMiB = [Math]::Max(2048, [Math]::Min(8192, $vm.MemMiB)) }
        if ($vm.State -ne 'Off') {
          $a = Read-Host "ВМ '$($vm.Name)' сейчас $($vm.State). Выключить её штатно (Stop-VM)? [y/N]"
          if ($a -match '^[yYдД]') { Stop-VM -Name $vm.Name; Say "ВМ $($vm.Name) выключена" } else { Say 'ВМ не выключена — диск занят'; $ok = $false }
        }
      }
    }
  } catch { Say "Hyper-V недоступен ($($_.Exception.Message)) — укажите -Vhdx"; if (-not $PreflightOnly) { $ok = $false } }
}
if ($MemoryMiB -eq 0) { $MemoryMiB = 4096 }
# Диск должен быть виден из ЭТОГО окна: сетевые диски и диски, подключённые через subst, в окне администратора
# не видны (другой сеанс входа), даже если Hyper-V их показывает.
while ($Vhdx -and -not (Test-Path $Vhdx)) {
  Say "НЕТ: файл диска '$Vhdx' не найден из этого окна."
  Say '  Возможные причины: диск перемещён или удалён; буква диска — сетевой диск или subst (в окне администратора не видна); внешний диск не подключён.'
  if ($PreflightOnly) { $ok = $false; break }
  $Vhdx = (Read-Host 'Введите полный путь к .vhdx (можно UNC \\сервер\папка\диск.vhdx), Enter — отмена').Trim('"', ' ')
  if (-not $Vhdx) { Finish 'путь к диску гостя не указан' }
}
# Разностный диск (контрольная точка, .avhdx): QEMU его не читает. Собираем из цепочки отдельную полную копию
# штатным Convert-VHD — диски ВМ и её контрольные точки при этом не меняются.
$vhdInfo = $null
if ($Vhdx -and (Test-Path $Vhdx)) { try { Import-Module Hyper-V -ErrorAction Stop; $vhdInfo = Get-VHD -Path $Vhdx -ErrorAction Stop } catch { } }
$isDiff = ($vhdInfo -and "$($vhdInfo.VhdType)" -eq 'Differencing') -or ($Vhdx -match '\.avhdx$')
if ($isDiff) {
  Say "Диск '$Vhdx' — разностный (контрольная точка). QEMU читает только полный диск."
  $chainOk = $true
  $cur = $vhdInfo
  $used = 0
  while ($cur) {
    $used += $cur.FileSize
    Say ("  цепочка: {0} ({1}, {2:N1} ГиБ)" -f $cur.Path, $cur.VhdType, ($cur.FileSize / 1GB))
    if ("$($cur.VhdType)" -ne 'Differencing') { break }
    if (-not $cur.ParentPath -or -not (Test-Path $cur.ParentPath)) { Say "НЕТ: родительский диск '$($cur.ParentPath)' не найден — цепочка контрольных точек разорвана"; $chainOk = $false; break }
    try { $cur = Get-VHD -Path $cur.ParentPath -ErrorAction Stop } catch { Say "НЕТ: не читается '$($cur.ParentPath)': $($_.Exception.Message)"; $chainOk = $false; break }
  }
  if (-not $vhdInfo) { Say 'НЕТ: без модуля Hyper-V цепочку не собрать — удалите контрольные точки ВМ в Hyper-V и укажите основной .vhdx'; $chainOk = $false }
  if (-not $chainOk) { $ok = $false }
  elseif (-not $PreflightOnly) {
    $flat = Join-Path (Split-Path $Vhdx) 'ElasticMem-qemu-copy.vhdx'
    $drive = (Get-Item (Split-Path $Vhdx)).PSDrive
    $freeGiB = if ($drive.Free) { [int]($drive.Free / 1GB) } else { -1 }
    $needGiB = [int][Math]::Ceiling($used / 1GB)
    if ((Test-Path $flat) -and (Get-Item $flat).LastWriteTime -gt (Get-Item $Vhdx).LastWriteTime) {
      $q = Read-Host "Есть копия для QEMU новее контрольной точки: $flat. Использовать её? [Y/n]"
      if ($q -notmatch '^[nNнН]') { $Vhdx = $flat } else { Remove-Item $flat -Force }
    }
    if ($Vhdx -ne $flat) {
      Say "Нужно до ~$needGiB ГиБ свободного места на $($drive.Name):, свободно $freeGiB ГиБ."
      $q = Read-Host "Собрать полную копию диска для QEMU в $flat (оригинал ВМ не меняется, займёт несколько минут)? [Y/n]"
      if ($q -match '^[nNнН]') { Finish 'нужна полная копия диска или ВМ без контрольных точек' }
      if ($freeGiB -ge 0 -and $freeGiB -lt $needGiB) { Finish "мало места на $($drive.Name): для копии (нужно ~$needGiB ГиБ)" }
      $t0 = Get-Date
      try { Convert-VHD -Path $Vhdx -DestinationPath $flat -VHDType Dynamic -ErrorAction Stop } catch { Say "Convert-VHD: $($_.Exception.Message)"; Finish 'не удалось собрать копию диска' }
      Say ("Копия собрана за {0:N0} с: {1}" -f ((Get-Date) - $t0).TotalSeconds, $flat)
      $Vhdx = $flat
    }
  }
}
Say "Диск: $Vhdx; прошивка: $fw; память гостя: $MemoryMiB МиБ"
if ($PreflightOnly) { Finish $(if ($ok) { 'предварительные проверки пройдены' } else { 'есть что исправить (см. строки НЕТ/НУЖНО)' }) }
if (-not $ok) { Finish 'предварительные проверки не пройдены' }
Write-Host ''
Say 'Диску гостя нужна подготовка для QEMU: загрузочный драйвер AHCI (иначе синий экран INACCESSIBLE_BOOT_DEVICE) и разрешённый RDP.'
$a = Read-Host 'Подготовить диск автоматически с хоста, без загрузки гостя (рекомендуется; делается резервная копия куста SYSTEM)? [Y/n]'
if ($a -notmatch '^[nNнН]') {
  try {
    $pd = @(& (Join-Path $PSScriptRoot 'Prepare-Disk.ps1') -Vhdx $Vhdx *>&1 | ForEach-Object { Say "$_"; "$_" })
    if ($pd -contains 'AutoAdminLogon=1') {
      Say 'В госте включён автовход: с ним окно «только Edge» не откроется (RemoteApp подключается к уже открытому рабочему столу).'
      $q = Read-Host 'Отключить автовход в госте? Вход будет по паролю учётной записи гостя [Y/n]'
      if ($q -notmatch '^[nNнН]') { & (Join-Path $PSScriptRoot 'Prepare-Disk.ps1') -Vhdx $Vhdx -DisableAutoLogon *>&1 | ForEach-Object { Say "$_" } }
    }
  } catch { Say "Prepare-Disk: $($_.Exception.Message)"; Finish 'не удалось подготовить диск автоматически — запустите Prepare-Guest.ps1 внутри гостя в Hyper-V и повторите' }
} else {
  $a = Read-Host 'Тогда Prepare-Guest.ps1 уже запускался внутри гостя? [y/N]'
  if ($a -notmatch '^[yYдД]') { Finish 'подготовьте диск: пункт 0 с автоматической подготовкой, либо Prepare-Guest.ps1 внутри гостя в Hyper-V' }
}

# ---------- самопроверка пейджера на настоящем гипервизоре (без Windows-гостя) ----------
$st = Join-Path $PSScriptRoot 'whp-selftest.exe'
# RAM на placeholder'ах (восстановление без остановки потоков) — только если самопроверка с ней прошла на этом ПК
$placeholder = 'on'
function Invoke-SelfTest([string]$ph, [string]$logName) {
  $env:EM_PAGER = '1'; $env:EM_PAGER_START_DELAY_S = '0'; $env:EM_PAGER_IDLE_MS = '300'; $env:EM_PAGER_LOG = (Join-Path $rep $logName)
  $env:EM_PAGER_PLACEHOLDER = $(if ($ph -eq 'on') { '1' } else { '0' })
  Push-Location $PSScriptRoot
  $out = & $st 512 60 2 2>&1
  Pop-Location
  Remove-Item Env:EM_PAGER, Env:EM_PAGER_START_DELAY_S, Env:EM_PAGER_IDLE_MS, Env:EM_PAGER_LOG, Env:EM_PAGER_PLACEHOLDER -ErrorAction SilentlyContinue
  $out | ForEach-Object { Say "$_" }
  $pl = Get-Content (Join-Path $rep $logName) -Raw -ErrorAction SilentlyContinue
  $atomic = @(([regex]'atomic_restores=(\d+)').Matches("$pl") | ForEach-Object { [int64]$_.Groups[1].Value } | Sort-Object -Descending)[0]
  [pscustomobject]@{ v = "$out"; ph = ("$pl" -match 'placeholder_ram base='); atomic = [int64]$atomic }
}
if ($Mode -eq 'pager' -and (Test-Path $st)) {
  Say 'Самопроверка пейджера на этом гипервизоре: маленькая ВМ на 60 с, без Windows-гостя (RAM на placeholder''ах).'
  $t = Invoke-SelfTest 'on' 'selftest-pager.log'
  if ($t.ph) { Say "RAM на placeholder'ах: да, восстановлений без остановки потоков: $($t.atomic)" } else { Say "RAM на placeholder'ах недоступна на этом ПК (см. selftest-pager.log) — восстановление с остановкой потоков, как раньше" }
  if ($t.v -match 'verdict=FAIL' -and $t.ph) {
    Say 'Самопроверка с RAM на placeholder''ах не прошла — повторяю без них.'
    $placeholder = 'off'
    $t = Invoke-SelfTest 'off' 'selftest-pager-noph.log'
  }
  if (-not $t.ph) { $placeholder = 'off' }
  if ($t.v -match 'verdict=FAIL') { Finish 'самопроверка пейджера на гипервизоре НЕ прошла — гостя с пейджером не запускаю (отчёт с журналом самопроверки)' }
  elseif ($t.v -match 'verdict=PASS') { Say 'Самопроверка пройдена.' }
  else { Say 'Самопроверка не выполнилась (см. строку выше) — продолжаю.' }
}

# ---------- как показывать гостя ----------
# Edge открывается как опубликованная программа RemoteApp (псевдоним ElasticMem-Edge, путь в госте ищет Prepare-Disk)
$edgeLine = @($pd | Where-Object { "$_" -like 'EDGE_GUEST_PATH=*' }) | Select-Object -Last 1
$edgePath = if ($edgeLine) { $edgeLine.Substring('EDGE_GUEST_PATH='.Length) } else { '' }
if ($edgeLine -eq 'EDGE_GUEST_PATH=' -and $View -ne 'desktop') {
  Say 'Edge на диске гостя не найден — окно только Edge недоступно, будет весь рабочий стол.'
  $View = 'desktop'
}
# RemoteApp есть не у всех гостей: в Server Core нет оболочки RAIL (rdpinit/rdpshell) — подключение проходит, а окна
# нет. Там Edge запускается программой сеанса (alternate shell): окно mstsc, внутри только Edge, без рабочего стола.
$raLine = @($pd | Where-Object { "$_" -like 'REMOTEAPP=*' }) | Select-Object -Last 1
$appMode = 'remoteapp'
if ("$raLine" -like 'REMOTEAPP=unsupported*' -and $edgePath -and $View -ne 'desktop') {
  $appMode = 'shell'
  Say "В этом госте нет RemoteApp ($($raLine.Substring(10))): Edge будет запущен как единственная программа сеанса RDP (окно mstsc, без рабочего стола)."
  if ("$raLine" -match 'server-core') { Say 'Внимание: Microsoft не поддерживает Edge в Server Core. Если окно сразу закроется — Edge здесь не работает; для приложений нужен гость с рабочим столом (Windows 10/11 или Server с «Возможностями рабочего стола»).' }
}
if (-not $View) {
  if ($Rdp) { $View = 'desktop' }
  else {
    $a = Read-Host 'Показывать: 1 — только окно браузера Edge из гостя (без окна QEMU, легче), 2 — весь рабочий стол гостя [1/2]'
    $View = if ($a -match '^\s*2') { 'desktop' } else { 'app' }
  }
}
Say $(if ($View -eq 'app') { "Вид: только окно Edge (RemoteApp), QEMU без своего окна" } else { 'Вид: весь рабочий стол гостя' })

# ---------- запуск ----------
$irq = 'on'
$started = $false
$guestRun = $true
# virtio (как синтетические устройства Hyper-V), если Prepare-Disk поставил драйверы в этом запуске; balloon — только
# с пейджером: QEMU на Windows не умеет отдавать страницы balloon ОС, это делает пейджер (гость их не трогает).
$virtio = $pd -contains 'VIRTIO=ok'
$net = if ($virtio) { 'virtio' } else { 'e1000e' }
$disk = if ($virtio) { 'virtio' } else { 'ahci' }
$useBalloon = $virtio -and $Mode -eq 'pager'
Say "Устройства гостя: сеть $net, диск $disk, balloon $(if ($useBalloon) { 'да' } else { 'нет' })$(if (-not $virtio) { ' (драйверы virtio не ставились: ответьте Y на подготовку диска)' })"
function Start-GuestOnce {
  $script:started = $false
  for ($try = 1; $try -le 2 -and -not $script:started; $try++) {
    try {
      & (Join-Path $PSScriptRoot 'Start-Guest.ps1') -Vhdx $Vhdx -ResetOverlay -Mode $Mode -Firmware $fw -MemoryMiB $MemoryMiB -Irqchip $script:irq -Headless:($View -eq 'app') -Net $net -Disk $script:disk -Balloon:$useBalloon -Placeholder $placeholder 2>&1 | ForEach-Object { Say "$_" }
      $script:started = [bool](Get-GuestProcess)
    } catch { Say "Start-Guest: $($_.Exception.Message)" }
    if (-not $script:started) {
      $err = Get-Content (Join-Path $Work 'qemu-err.txt') -Raw -ErrorAction SilentlyContinue
      if ($script:irq -eq 'on' -and "$err" -match 'nested virtualization|kernel-irqchip|irqchip') { Say 'Повтор с -Irqchip off'; $script:irq = 'off' } else { break }
    }
  }
}
Start-GuestOnce
if (-not $started) { Finish 'QEMU не запустился (см. qemu-err.txt в отчёте)' }

# QEMU не завершается, когда останавливает ВМ (в заголовке окна [Stopped]): статус берём по QMP. При остановке —
# снимок экрана гостя (на синем экране виден код ошибки) в отчёт, QEMU закрывается, отчёт собирается сразу.
function Test-GuestStopped([string]$when) {
  $q = Invoke-Qmp 'query-status'
  $st = if ($q -and $q.PSObject.Properties['return']) { "$($q.return.status)" } else { '' }
  if ($st -notin 'internal-error', 'io-error', 'paused', 'shutdown', 'guest-panicked', 'watchdog') { return }
  $png = Join-Path $rep "screen-$st.png"
  [void](Invoke-Qmp 'screendump' @{ filename = $png; format = 'png' })
  Say "QEMU остановил ВМ $when (статус $st). Снимок экрана гостя: $(Split-Path $png -Leaf)"
  if ($st -eq 'io-error') { Say 'ДИАГНОЗ: ошибка ввода-вывода диска гостя (io-error) — QEMU приостановил ВМ' }
  if ($st -eq 'guest-panicked') { Say 'ДИАГНОЗ: гость сообщил о панике / процессор гостя в неустранимом состоянии (guest-panicked)' }
  [void](Invoke-Qmp 'quit')
  Start-Sleep -Seconds 2
  Finish "ВМ остановлена $when (статус $st)"
}

# ---------- ожидание загрузки гостя ----------
Say "Жду загрузки гостя (RDP на 127.0.0.1:13389, до $BootTimeoutMin мин).$(if ($Engine -ne 'elasticvm') { ' В окне QEMU виден ход загрузки.' } else { ' ElasticVM без своего окна: гость появится в окне RDP.' })"
$t0 = Get-Date
$booted = $false
while (((Get-Date) - $t0).TotalMinutes -lt $BootTimeoutMin) {
  # диск virtio-blk не загрузился за 6 мин (или QEMU завершился) — тот же гость с диском AHCI, сеть остаётся virtio
  if ($disk -eq 'virtio' -and (((Get-Date) - $t0).TotalMinutes -gt 6 -or -not (Get-GuestProcess))) {
    Say 'Гость с диском virtio не загрузился — перезапускаю с диском AHCI (сеть virtio остаётся)'
    [void](Invoke-Qmp 'quit'); Start-Sleep -Seconds 3
    $q = Get-GuestProcess; if ($q) { Stop-Process -Id $q.Id -Force; Start-Sleep -Seconds 2 }
    $disk = 'ahci'
    Start-GuestOnce
    if (-not $started) { Finish 'QEMU не запустился (см. qemu-err.txt в отчёте)' }
    $t0 = Get-Date
    continue
  }
  if (-not (Get-GuestProcess)) { break }
  Test-GuestStopped 'во время загрузки'
  if (Test-Rdp) { $booted = $true; break }
  Start-Sleep -Seconds 10
}
Say ("Загрузка: {0} за {1:N0} с" -f $(if ($booted) { 'гость отвечает по RDP' } else { 'не дождался' }), ((Get-Date) - $t0).TotalSeconds)
if (-not (Get-GuestProcess)) { Finish 'QEMU завершился во время загрузки (если на экране был синий экран INACCESSIBLE_BOOT_DEVICE — не запускали Prepare-Guest.ps1)' }
if (-not $booted) { Say 'RDP не ответил: замеряю всё равно. В гость можно войти прямо в окне QEMU.' }

# ---------- окно гостя ----------
if ($Rdp) { & (Join-Path $PSScriptRoot 'Open-App.ps1') -Rdp $Rdp }
elseif ($booted -and $View -eq 'app') {
  if (-not $edgeLine) { Say 'Подготовка диска в этом запуске пропущена: Edge откроется, только если диск уже готовили этим набором.' }
  if ($appMode -eq 'shell') { & (Join-Path $PSScriptRoot 'Open-App.ps1') -Program $edgePath -Shell *>&1 | ForEach-Object { Say "$_" } }
  else { & (Join-Path $PSScriptRoot 'Open-App.ps1') -Program '||ElasticMem-Edge' *>&1 | ForEach-Object { Say "$_" } }
  Say 'Открываю только окно Edge из гостя. Введите логин и пароль учётной записи гостя; предупреждение о неизвестном издателе подключения — нормально, нажмите «Подключить».'
  $q = Read-Host 'Окно Edge открылось? Если нет, введите n — откроется весь рабочий стол гостя [Y/n]'
  if ($q -match '^[nNнН]') {
    Say 'Окно Edge не открылось — открываю весь рабочий стол гостя. Частые причины: гость без RemoteApp и без рабочего стола (Server Core — см. строку REMOTEAPP выше), автовход в госте (уже открыт рабочий стол), диск не подготовлен для RemoteApp, Edge в другой папке.'
    # закрыть только наше окно RemoteApp (app.rdp), другие подключения RDP на этом ПК не трогать
    Get-CimInstance Win32_Process -Filter "Name='mstsc.exe'" -ErrorAction SilentlyContinue | Where-Object { "$($_.CommandLine)" -match 'app\.rdp' } |
      ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
    Start-Process mstsc.exe -ArgumentList '/v:127.0.0.1:13389'
  }
}
elseif ($booted) {
  Start-Process mstsc.exe -ArgumentList '/v:127.0.0.1:13389'
  Say 'Открыл удалённый рабочий стол гостя (mstsc). Войдите учётной записью администратора гостя.'
}
if ($View -eq 'desktop') { Say "$(if ($Engine -ne 'elasticvm') { 'Войти в гостя можно и прямо в окне QEMU. ' })Запустите в госте приложения, которыми пользуетесь (браузер и т. п.)." }
# (переменные PowerShell не различают регистр: $mode — это тот же $Mode с ValidateSet, поэтому другое имя)
$what = if ($Mode -eq 'pager') { 'пейджера' } else { 'гостя без пейджера' }
Say "Замер $what $Minutes мин. Пользуйтесь приложениями в госте как обычно."
$mm = if ($Mode -eq 'pager') { 'track2' } else { 'idle' }
if ($mm -eq 'track2') {
  if ($useBalloon) { $env:EM_BALLOON = '1'; $env:EM_BALLOON_MAX_MIB = "$(if ($MemoryMiB) { $MemoryMiB } else { 4096 })"; Say 'Balloon: размер памяти гостя подстраивается под то, что он реально использует (как Dynamic Memory Hyper-V)' }
  & (Join-Path $PSScriptRoot 'Measure.ps1') -Mode track2 -Seconds ($Minutes * 60) 2>&1 | ForEach-Object { Add-Content -Path $log -Value "$_" -Encoding UTF8 }
} else {
  for ($t = 0; $t -lt $Minutes * 60; $t += 30) {
    Start-Sleep 30
    $snap = (Get-MemSnapshot "t$t") | ConvertTo-Json -Compress
    Add-Content -Path $log -Value "SNAP $snap" -Encoding UTF8
    if (-not (Get-GuestProcess)) { Say 'QEMU завершился во время замера'; break }
    Test-GuestStopped 'во время замера'
  }
}
if (-not (Get-GuestProcess)) { Finish 'QEMU завершился во время замера' }
Test-GuestStopped 'во время замера'
Say 'Gate 0 по памяти гостя (два снимка с паузой 60 с)'
& (Join-Path $PSScriptRoot 'Measure.ps1') -Mode pagestat 2>&1 | ForEach-Object { Add-Content -Path $log -Value "$_" -Encoding UTF8 }
$last = Get-Content (Join-Path $Work 'em-pager.log') -Tail 1 -ErrorAction SilentlyContinue
Say "Последняя строка пейджера: $last"
Write-Host ''
$a = Read-Host 'Завершить гостя? Выключите Windows в госте сами (Пуск -> Завершение работы) и нажмите Enter, или введите k, чтобы завершить QEMU принудительно'
if ($a -eq 'k') { $q = Get-GuestProcess; if ($q) { Stop-Process -Id $q.Id -Force } }
Finish 'проверка завершена'
