<#
Checks x64 builds on Windows 11 on Arm. For Windows 10/11 x64, pass -HostArchitecture X64.
-Executable: preview and CLI detection with the packaged executable.
-MeasureDetails: optionally compare GDI and USER objects after 20 and 220 toggles.
-ComTests: the isolated COM tests in the Rust test executable that
ci_rust_tests.ps1 -Mode Export saved. That file is never released.

No account, installed app, existing scheduled task or network is used:
- User folders point to a temporary directory for the child processes.
- Preview runs on a separate desktop that is never shown, so it cannot take focus.
- Preflight looks up w32tm.exe under SystemRoot. An empty folder there keeps the
  clock check offline. The placeholder codex.exe is unsigned and never started.
- Each COM test registers tasks only in its own CodexResetSmoke-<GUID> folder and
  passes only after deleting that folder.
#>
[CmdletBinding(DefaultParameterSetName = 'Package')]
param(
    [Parameter(ParameterSetName = 'Package')]
    [string] $Executable = 'dist/CodexResetManager-x64.exe',
    [Parameter(ParameterSetName = 'Package')][switch] $MeasureDetails,
    [Parameter(Mandatory, ParameterSetName = 'ComTests')][string] $ComTests,
    [Parameter(Mandatory, ParameterSetName = 'ComTests')][string] $Sha256,
    [ValidateSet('Arm64', 'X64')][string] $HostArchitecture = 'Arm64'
)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false

Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;

public sealed class PreviewCheck
{
    public int HostMachine, ProcessMachine, Controls;
    public uint ExitCode;
    public string Title, RunningAction, PausedAction, RunningStatus, PausedStatus;
    public bool Measure;
    public string Handles;
    [DllImport("user32.dll")] static extern uint GetGuiResources(IntPtr process, int kind);

    public static int Host()
    {
        try
        {
            ushort wow, host;
            Require(IsWow64Process2((IntPtr)(-1), out wow, out host), "IsWow64Process2");
            return host;
        }
        catch (EntryPointNotFoundException)
        {
            // IsWow64Process2 was introduced after Windows 10 version 1703.
            SYSTEM_INFO info;
            GetNativeSystemInfo(out info);
            if (info.Architecture != 9) throw; // PROCESSOR_ARCHITECTURE_AMD64 only
            return 0x8664;
        }
    }

    public static PreviewCheck Run(string exe, bool measure = false)
    {
        string name = "CodexResetCheck-" + Guid.NewGuid().ToString("N");
        IntPtr desktop = CreateDesktopW(name, null, IntPtr.Zero, 0, 0x10000000, IntPtr.Zero);
        Require(desktop != IntPtr.Zero, "CreateDesktop");
        try
        {
            PreviewCheck result = new PreviewCheck { Measure = measure };
            Exception error = null;
            // Windows can only be found and messaged from a thread on their desktop.
            Thread thread = new Thread(delegate()
            {
                try
                {
                    Require(SetThreadDesktop(desktop), "SetThreadDesktop");
                    result.Inspect(exe, name);
                }
                catch (Exception e) { error = e; }
            });
            thread.Start();
            thread.Join();
            if (error != null) throw new InvalidOperationException(error.Message, error);
            return result;
        }
        finally { CloseDesktop(desktop); }
    }

    void CheckDetails(IntPtr window, IntPtr process)
    {
        IntPtr details = GetDlgItem(window, 3);
        string initial = Text(details);
        uint gdi = 0, user = 0;
        for (int count = 1; count <= 220; count++) {
            Send(window, 0x111, 3);
            Thread.Sleep(250);
            if ((Text(details) == initial) != (count % 2 == 0))
                throw new InvalidOperationException("Details did not toggle");
            if (count % 20 != 0) continue;
            uint g = GetGuiResources(process, 0), u = GetGuiResources(process, 1);
            if (g == 0 || u == 0) throw new InvalidOperationException("Could not read GUI resources");
            Handles += count + ": " + g + "/" + u + "  ";
            if (count == 20) { gdi = g; user = u; }
            if (count == 220 && (g > gdi + 2 || u > user + 2))
                throw new InvalidOperationException("GDI/USER objects grew: " + Handles);
        }
    }

    void Inspect(string exe, string desktop)
    {
        STARTUPINFO start = new STARTUPINFO();
        start.cb = Marshal.SizeOf(typeof(STARTUPINFO));
        start.lpDesktop = desktop;
        start.dwFlags = 0x80; // STARTF_FORCEOFFFEEDBACK
        PROCESS_INFORMATION child;
        Require(CreateProcessW(exe, new StringBuilder("\"" + exe + "\" preview"), IntPtr.Zero, IntPtr.Zero,
            false, 0, IntPtr.Zero, null, ref start, out child), "CreateProcess");
        try
        {
            HostMachine = Host();
            if (HostMachine == 0x8664)
            {
                // ProcessMachineTypeInfo requires Windows 11. On an x64 host
                // the PE check plus a non-WOW64 child proves native x64.
                bool wow;
                Require(IsWow64Process(child.hProcess, out wow), "IsWow64Process");
                ProcessMachine = wow ? 0x014c : 0x8664;
            }
            else
            {
                // Keep the process-level check for x64 emulation on ARM64.
                PROCESS_MACHINE_INFORMATION machine;
                Require(GetProcessInformation(child.hProcess, 9, out machine, 8), "GetProcessInformation");
                ProcessMachine = machine.ProcessMachine;
            }

            IntPtr window = IntPtr.Zero;
            for (int i = 0; i < 300 && !IsWindowVisible(window); i++)
            {
                if (WaitForSingleObject(child.hProcess, 100) == 0)
                    throw new InvalidOperationException("Preview exited before showing its window");
                window = FindWindowW("CodexReset.Preview", null);
            }
            if (!IsWindowVisible(window)) throw new TimeoutException("Preview showed no window within 30 seconds");
            Send(window, 0, 0); // WM_NULL returns once the message loop is running.

            Title = Text(window);
            foreach (int id in new int[] { 1, 2, 3, 4, 5, 6, 7, 8, 9, 10 })
                if (GetDlgItem(window, id) != IntPtr.Zero) Controls++;
            if (Measure) CheckDetails(window, child.hProcess);
            // Pause switches the in-memory sample state and relabels the button.
            RunningAction = Text(GetDlgItem(window, 2));
            RunningStatus = AccessibleStatus(window);
            Send(window, 0x111, 2);
            PausedAction = Text(GetDlgItem(window, 2));
            PausedStatus = AccessibleStatus(window);

            Require(PostMessageW(window, 0x10, IntPtr.Zero, IntPtr.Zero), "PostMessage");
            if (WaitForSingleObject(child.hProcess, 15000) != 0)
                throw new TimeoutException("Preview did not exit after WM_CLOSE");
            Require(GetExitCodeProcess(child.hProcess, out ExitCode), "GetExitCodeProcess");
        }
        finally
        {
            if (WaitForSingleObject(child.hProcess, 0) != 0)
            {
                TerminateProcess(child.hProcess, 1);
                WaitForSingleObject(child.hProcess, 5000);
            }
            CloseHandle(child.hThread);
            CloseHandle(child.hProcess);
        }
    }

    static void Require(bool ok, string call)
    {
        if (!ok) throw new Win32Exception(Marshal.GetLastWin32Error(), call + " failed");
    }

    static void Send(IntPtr window, uint message, int id)
    {
        IntPtr reply;
        Require(SendMessageTimeoutW(window, message, (IntPtr)id, IntPtr.Zero, 2, 10000, out reply) != IntPtr.Zero,
            "SendMessageTimeout");
    }

    [DllImport("oleacc.dll")]
    static extern int AccessibleObjectFromWindow(IntPtr control, uint id, ref Guid iid,
        [MarshalAs(UnmanagedType.Interface)] out object accessible);

    // Read the role across processes. GetWindowText alone succeeds even if
    // the owner-drawn status is exposed to screen readers as a graphic.
    static string AccessibleStatus(IntPtr window)
    {
        const uint OBJID_CLIENT = 0xfffffffc;
        const int ROLE_SYSTEM_STATICTEXT = 0x29;
        Guid iid = new Guid("618736E0-3C3D-11CF-810C-00AA00389B71"); // IAccessible
        object client;
        int hr = AccessibleObjectFromWindow(GetDlgItem(window, 10), OBJID_CLIENT, ref iid, out client);
        Marshal.ThrowExceptionForHR(hr);
        if (client == null) throw new InvalidOperationException("Missing accessible status");
        try
        {
            const System.Reflection.BindingFlags get = System.Reflection.BindingFlags.GetProperty;
            object[] self = { 0 };
            Type type = client.GetType();
            int role = Convert.ToInt32(type.InvokeMember("accRole", get, null, client, self));
            if (role != ROLE_SYSTEM_STATICTEXT)
                throw new InvalidOperationException("Unexpected status role: " + role);
            return (string)type.InvokeMember("accName", get, null, client, self);
        }
        finally { Marshal.ReleaseComObject(client); }
    }

    static string Text(IntPtr window)
    {
        StringBuilder text = new StringBuilder(256);
        GetWindowTextW(window, text, text.Capacity);
        return text.ToString();
    }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    struct STARTUPINFO
    {
        public int cb;
        public string lpReserved, lpDesktop, lpTitle;
        public int dwX, dwY, dwXSize, dwYSize, dwXCountChars, dwYCountChars, dwFillAttribute, dwFlags;
        public short wShowWindow, cbReserved2;
        public IntPtr lpReserved2, hStdInput, hStdOutput, hStdError;
    }
    [StructLayout(LayoutKind.Sequential)]
    struct PROCESS_INFORMATION { public IntPtr hProcess, hThread; public int processId, threadId; }
    [StructLayout(LayoutKind.Sequential)]
    struct PROCESS_MACHINE_INFORMATION { public ushort ProcessMachine, Reserved; public uint Attributes; }
    // SYSTEM_INFO is 48 bytes on 64-bit systems. Only its first WORD is needed.
    [StructLayout(LayoutKind.Explicit, Size = 48)]
    struct SYSTEM_INFO { [FieldOffset(0)] public ushort Architecture; }
    [DllImport("kernel32")] static extern void GetNativeSystemInfo(out SYSTEM_INFO info);
    [DllImport("kernel32", SetLastError = true)] static extern bool IsWow64Process(IntPtr process, out bool wow);

    [DllImport("user32", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern IntPtr CreateDesktopW(string name, string device, IntPtr mode, int flags, uint access, IntPtr security);
    [DllImport("user32", SetLastError = true)] static extern bool SetThreadDesktop(IntPtr desktop);
    [DllImport("user32", SetLastError = true)] static extern bool CloseDesktop(IntPtr desktop);
    [DllImport("user32", CharSet = CharSet.Unicode)] static extern IntPtr FindWindowW(string type, string title);
    [DllImport("user32")] static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32")] static extern IntPtr GetDlgItem(IntPtr window, int id);
    [DllImport("user32", CharSet = CharSet.Unicode)] static extern int GetWindowTextW(IntPtr window, StringBuilder text, int size);
    [DllImport("user32", SetLastError = true)]
    static extern IntPtr SendMessageTimeoutW(IntPtr window, uint message, IntPtr w, IntPtr l, uint flags, uint timeout, out IntPtr reply);
    [DllImport("user32", SetLastError = true)] static extern bool PostMessageW(IntPtr window, uint message, IntPtr w, IntPtr l);
    [DllImport("kernel32", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern bool CreateProcessW(string exe, StringBuilder command, IntPtr process, IntPtr thread, bool inherit,
        uint flags, IntPtr environment, string directory, ref STARTUPINFO start, out PROCESS_INFORMATION child);
    [DllImport("kernel32", SetLastError = true)]
    static extern bool IsWow64Process2(IntPtr process, out ushort wow, out ushort host);
    [DllImport("kernel32", SetLastError = true)]
    static extern bool GetProcessInformation(IntPtr process, int kind, out PROCESS_MACHINE_INFORMATION data, uint size);
    [DllImport("kernel32", SetLastError = true)] static extern bool GetExitCodeProcess(IntPtr process, out uint code);
    [DllImport("kernel32")] static extern uint WaitForSingleObject(IntPtr handle, uint milliseconds);
    [DllImport("kernel32")] static extern bool TerminateProcess(IntPtr process, uint code);
    [DllImport("kernel32")] static extern bool CloseHandle(IntPtr handle);
}
'@

$report = [Collections.Generic.List[string]]::new()
function Assert-Equal([string] $What, $Actual, $Expected) {
    if ("$Actual" -cne "$Expected") { throw "${What}: got '$Actual', expected '$Expected'" }
    $report.Add("- ${What}: $Actual")
}
function Format-Machine([int] $Machine) {
    switch ($Machine) { 0x8664 { 'X64' } 0xAA64 { 'Arm64' } default { '0x{0:X4}' -f $Machine } }
}
# Reading the pipeline waits for this windowless application.
function Assert-CommandError([string] $What, [string[]] $Arguments, [string] $Code) {
    $output = (& $exe @Arguments | Out-String).Trim()
    Assert-Equal $What "exit $LASTEXITCODE $output" "exit 1 {""error"":""$Code""}"
}
# Packages maps each platform package to the architecture named in its version.
function New-CliFixture([string] $AppData, [hashtable] $Packages) {
    $package = Join-Path $AppData 'npm\node_modules\@openai\codex'
    $null = New-Item -ItemType Directory -Path $package
    $version = '0.144.3'
    Set-Content -LiteralPath "$package\package.json" -Encoding ascii -Value (
        @{ name = '@openai/codex'; version = $version } | ConvertTo-Json)
    foreach ($arch in $Packages.Keys) {
        $triple = @{ x64 = 'x86_64'; arm64 = 'aarch64' }[$arch]
        $platform = "$package\node_modules\@openai\codex-win32-$arch"
        $bin = "$platform\vendor\$triple-pc-windows-msvc\bin"
        $null = New-Item -ItemType Directory -Path $bin
        Set-Content -LiteralPath "$platform\package.json" -Encoding ascii -Value (
            @{ name = '@openai/codex'; version = "$version-win32-$($Packages[$arch])" } | ConvertTo-Json)
        Set-Content -LiteralPath "$bin\codex.exe" -Encoding ascii -Value 'placeholder'
    }
}

# Every test runs in its own process, even after a failure. libtest also succeeds
# when a name matches nothing, so the counts must be exact.
function Test-IsolatedCom {
    Assert-Equal 'Windows architecture' (Format-Machine ([PreviewCheck]::Host())) $HostArchitecture
    $names = 'install::scheduler_rollback', 'controller::retire_before_selecting_successor',
        'install::recovery::tests::interrupted_updates',
        'install::recovery::update_tests::windows_file_only_repair',
        'controller::pause_tests::windows_task_stays_verifiable_after_disabling',
        'tasks::tests::windows_plans_every_start_before_the_cutoff',
        'controller::pause_tests::confirmed_missing_tasks_can_be_retired_by_direct_pause',
        'tasks::lookup_tests::inventory_reads_hidden_tasks_and_refreshes_definitions',
        'tasks::lookup_tests::missing_folder_and_missing_task_are_distinct'
    $passed = 0
    # The tests must not need the repository as the current directory.
    Set-Location -LiteralPath $root
    foreach ($name in $names) {
        $lines = @(& $exe --ignored --exact $name --test-threads=1 2>&1 | ForEach-Object { "$_" })
        $exit = $LASTEXITCODE
        $lines | Write-Host
        $ok = @($lines -cmatch "^test $name \.\.\. ok$").Count
        $results = @($lines -cmatch '^test result: ')
        if ($exit -eq 0 -and $ok -eq 1 -and $results.Count -eq 1 -and
            $results[0] -cmatch '^test result: ok\. 1 passed; 0 failed; 0 ignored; 0 measured; ') {
            $report.Add("- ${name}: 1 passed")
            $passed++
        } else {
            Write-Host "::error::$name did not report exactly 1 passed test (exit $exit)"
        }
    }
    Assert-Equal 'Isolated COM tests passed' $passed $names.Count
}

function Test-Package {
    $version = & $exe --version | ConvertFrom-Json
    Assert-Equal 'Version command' $LASTEXITCODE 0
    Assert-Equal 'Package version format' ($version.version -cmatch '^\d+\.\d+\.\d+(?:-[a-zA-Z0-9.-]+)?$') $true
    $storage = & $exe storage | ConvertFrom-Json
    Assert-Equal 'Storage command' $LASTEXITCODE 0
    Assert-Equal 'Files in a clean profile' $storage.runnerFiles 0
    Assert-Equal 'Runner bytes in a clean profile' $storage.runnerBytes 0
    Assert-Equal 'Reclaimable bytes in a clean profile' $storage.reclaimableBytes 0
    Assert-Equal 'Storage estimate available' ($null -eq $storage.unavailableReason) $true
    $preview = [PreviewCheck]::Run($exe, $MeasureDetails.IsPresent)
    if ($MeasureDetails) { "GDI/USER by toggle count: $($preview.Handles)" }
    Assert-Equal 'Windows architecture' (Format-Machine $preview.HostMachine) $HostArchitecture
    Assert-Equal 'Preview process architecture' (Format-Machine $preview.ProcessMachine) 'X64'
    Assert-Equal 'Preview window has a title' ($preview.Title -like 'Codex ?*') $true
    Assert-Equal 'Preview controls' $preview.Controls 10
    Assert-Equal 'Preview pause button changes' (
        $preview.RunningAction -and $preview.PausedAction -and $preview.RunningAction -cne $preview.PausedAction) $true
    Assert-Equal 'Accessible status text changes on pause' (
        $preview.RunningStatus -and $preview.PausedStatus -and $preview.RunningStatus -cne $preview.PausedStatus) $true
    Assert-Equal 'Preview exit code' $preview.ExitCode 0

    Assert-CommandError 'Unsupported argument' '--unsupported' 'COMMAND'

    $env:SystemRoot = "$root\no-system"
    $null = New-Item -ItemType Directory -Path $env:SystemRoot
    # SIGNATURE means that one CLI was selected and its unsigned placeholder was rejected.
    $cases = @(
        @{ Name = 'No CLI'; Code = 'NO_CLI' }
        @{ Name = 'CLI without a Windows package'; Packages = @{}; Code = 'CLI_PATH' }
        @{ Name = 'Arm64 CLI'; Packages = @{ arm64 = 'arm64' }; Code = 'SIGNATURE' }
        @{ Name = 'x64 CLI'; Packages = @{ x64 = 'x64' }; Code = 'SIGNATURE' }
        @{ Name = 'Arm64 CLI with an x64 version'; Packages = @{ arm64 = 'x64' }; Code = 'CLI_VERSION' }
        @{ Name = 'Both x64 and Arm64 CLIs'; Packages = @{ x64 = 'x64'; arm64 = 'arm64' }; Code = 'CLI_PATH' }
    )
    for ($i = 0; $i -lt $cases.Count; $i++) {
        $env:APPDATA = "$root\roaming\$i"
        if ($cases[$i].ContainsKey('Packages')) { New-CliFixture $env:APPDATA $cases[$i].Packages }
        Assert-CommandError $cases[$i].Name 'preflight' $cases[$i].Code
    }
}

$exe = (Resolve-Path -LiteralPath $(if ($ComTests) { $ComTests } else { $Executable })).Path
$sha = (Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash.ToLowerInvariant()
if ($ComTests) {
    Assert-Equal 'SHA256 from the build job' $sha $Sha256
} else {
    $listed = (Get-Content -Raw -LiteralPath (Join-Path (Split-Path $exe) 'SHA256SUMS.txt')).Trim()
    Assert-Equal 'SHA256SUMS.txt entry' "$sha  $(Split-Path $exe -Leaf)" $listed
}

$bytes = [IO.File]::ReadAllBytes($exe)
$pe = [BitConverter]::ToInt32($bytes, 0x3C)
if ([BitConverter]::ToUInt32($bytes, $pe) -ne 0x4550) { throw 'Not a Windows executable' }
Assert-Equal 'PE machine' (Format-Machine ([BitConverter]::ToUInt16($bytes, $pe + 4))) 'X64'

# Get-Item expands an 8.3 alias such as RUNNER~1, which the cleanup check needs.
$temp = (Get-Item -LiteralPath ([IO.Path]::GetTempPath())).FullName
$nameOfRoot = "codex-reset-arm-$([guid]::NewGuid().ToString('N'))"
$root = Join-Path $temp $nameOfRoot
$folders = @{
    APPDATA = "$root\roaming"; LOCALAPPDATA = "$root\local"; USERPROFILE = "$root\profile"
    CODEX_HOME = "$root\codex"; TEMP = "$root\temp"; TMP = "$root\temp"
}
$saved = @{ SystemRoot = $env:SystemRoot }
foreach ($name in $folders.Keys) { $saved[$name] = [Environment]::GetEnvironmentVariable($name) }
$start = Get-Location
try {
    foreach ($name in $folders.Keys) {
        $null = New-Item -ItemType Directory -Force -Path $folders[$name]
        [Environment]::SetEnvironmentVariable($name, $folders[$name])
    }
    if ($ComTests) { Test-IsolatedCom } else { Test-Package }
    Assert-Equal 'App data created' (Test-Path -LiteralPath "$root\local\CodexResetCredit") $false
} finally {
    Set-Location -LiteralPath $start.Path
    foreach ($name in $saved.Keys) { [Environment]::SetEnvironmentVariable($name, $saved[$name]) }
    if (Test-Path -LiteralPath $root) {
        $dir = Get-Item -LiteralPath $root
        if ($dir.LinkType -or $dir.Parent.FullName -ne $temp.TrimEnd('\') -or $dir.Name -ne $nameOfRoot) {
            throw 'Unexpected fixture directory'
        }
        Remove-Item -LiteralPath $dir.FullName -Recurse
    }
}

$subject = if ($ComTests) { 'Isolated COM tests (x64 build)' } else { 'Packaged x64 executable' }
$title = "$subject on $HostArchitecture Windows: $($report.Count) checks passed"
if ($env:GITHUB_STEP_SUMMARY) {
    Add-Content $env:GITHUB_STEP_SUMMARY -Encoding utf8 -Value (@("### $title") + $report + '')
}
$report
$title
exit 0
