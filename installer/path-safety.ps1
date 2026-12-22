# The collector and maintenance scripts run elevated, so every existing ancestor of
# their directory must prevent an ordinary user from renaming it or granting
# themselves deletion of its children. The user-chosen directory only holds
# ordinary-privilege programs and may live under any fixed-disk folder.
$InstallDataFolders = @('TimelensData', 'Data')

function Assert-InstallDirectory([string] $Path, [switch] $RequireProtectedAncestors) {
    $full = [IO.Path]::GetFullPath($Path).TrimEnd('\')
    $root = [IO.Path]::GetPathRoot($full)
    if ($full.Length -le $root.Length -or ([IO.DriveInfo]::new($root)).DriveType -ne [IO.DriveType]::Fixed) {
        throw 'Select a dedicated application directory on a fixed local disk.'
    }
    $trusted = @('S-1-5-18', 'S-1-5-32-544', 'S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464')
    $parent = Split-Path -Parent $full
    while ($parent) {
        if (Test-Path -LiteralPath $parent) {
            $item = Get-Item -LiteralPath $parent -Force
            if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'Installation paths cannot traverse reparse points.' }
        }
        if ($RequireProtectedAncestors -and (Test-Path -LiteralPath $parent)) {
            $acl = Get-Acl -LiteralPath $parent
            $owner = $acl.GetOwner([Security.Principal.SecurityIdentifier]).Value
            if ($owner -notin $trusted) { throw "The parent directory is owned by an ordinary user and can be replaced: $parent. Choose Program Files or an administrator-protected folder." }
            foreach ($rule in $acl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier])) {
                if ($rule.AccessControlType -ne [Security.AccessControl.AccessControlType]::Allow -or
                    ($rule.PropagationFlags -band [Security.AccessControl.PropagationFlags]::InheritOnly) -or
                    $rule.IdentityReference.Value -in $trusted) { continue }
                # DELETE, WRITE_DAC, WRITE_OWNER, FILE_DELETE_CHILD.
                if ([long]$rule.FileSystemRights -band 0xD0040) {
                    throw "An ordinary principal can replace the installation parent: $parent. Choose an administrator-protected folder."
                }
            }
        }
        $parent = Split-Path -Parent $parent
    }
    if (Test-Path -LiteralPath $full) {
        if ((Get-Item -LiteralPath $full -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'The installation directory cannot be a link.' }
        # The ordinary-privilege directory may hold the user's dataset in its
        # TimelensData folder (Data before it). Only those folders themselves are
        # checked; their contents belong to the user.
        $children = @(Get-ChildItem -LiteralPath $full -Force)
        $data = @($children | Where-Object { $_.Name -in $InstallDataFolders -and -not $RequireProtectedAncestors })
        foreach ($folder in $data) {
            if (-not $folder.PSIsContainer -or ($folder.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
                throw "The $($folder.Name) folder in the installation directory must be a plain directory."
            }
        }
        $children = @($children | Where-Object { $_ -notin $data })
        $nested = @($children | Where-Object { $_.PSIsContainer -and -not ($_.Attributes -band [IO.FileAttributes]::ReparsePoint) } | ForEach-Object { Get-ChildItem -LiteralPath $_.FullName -Force -Recurse })
        foreach ($item in $children + $nested) {
            if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'Installation files cannot be links.' }
            $relative = $item.FullName.Substring($full.Length + 1)
            # The .lnk is the uninstall shortcut to the uninstaller under Program Files,
            # named in Setup's language: Simplified Chinese, English, Traditional
            # Chinese, Japanese or Korean.
            if ($relative -notmatch '^(Timelens(?:\.Collector|\.AI)?\.exe|(?:\u5378\u8f7d Timelens|Uninstall Timelens|\u89e3\u9664\u5b89\u88dd Timelens|Timelens \u3092\u30a2\u30f3\u30a4\u30f3\u30b9\u30c8\u30fc\u30eb\u3059\u308b|Timelens \uc81c\uac70)\.lnk|unins\d+\.(exe|dat|msg)|internal(?:\\(register-tasks|unregister-tasks|maintenance|path-safety)\.ps1)?)$') {
                throw "The selected directory contains unrelated files. Select a dedicated Timelens folder: $relative"
            }
        }
    }
    return $full
}

# Path names say nothing about what they lead to a moment later. An open handle
# does: it stays on the folder or file it was opened on, and because it does not
# share deletion, neither that nor any folder above it can be renamed or replaced
# until it is closed.
$PathHandleSource = @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;
using Microsoft.Win32.SafeHandles;

namespace Timelens {
    public static class PathHandle {
        [StructLayout(LayoutKind.Sequential)]
        private struct Information {
            public uint Attributes;
            public System.Runtime.InteropServices.ComTypes.FILETIME Created, Accessed, Written;
            public uint Volume, SizeHigh, SizeLow, Links, IndexHigh, IndexLow;
        }

        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        private static extern SafeFileHandle CreateFileW(string name, uint access, uint share,
            IntPtr security, uint disposition, uint flags, IntPtr template);
        [DllImport("kernel32.dll", SetLastError = true)]
        [return: MarshalAs(UnmanagedType.Bool)]
        private static extern bool GetFileInformationByHandle(SafeFileHandle handle, out Information information);
        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        private static extern uint GetFinalPathNameByHandleW(SafeFileHandle handle, StringBuilder path, uint length, uint flags);
        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        private static extern uint GetLongPathNameW(string name, StringBuilder path, uint length);
        [DllImport("advapi32.dll", SetLastError = true)]
        [return: MarshalAs(UnmanagedType.Bool)]
        private static extern bool SetKernelObjectSecurity(SafeFileHandle handle, uint parts, byte[] descriptor);

        // A link itself with followLinks false, what it leads to otherwise.
        public static SafeFileHandle Open(string path, uint access, uint share, bool followLinks) {
            // OPEN_EXISTING; FILE_FLAG_BACKUP_SEMANTICS opens folders too, and
            // FILE_FLAG_OPEN_REPARSE_POINT stops at a link.
            uint flags = 0x02000000u | (followLinks ? 0u : 0x00200000u);
            SafeFileHandle handle = CreateFileW(path, access, share, IntPtr.Zero, 3, flags, IntPtr.Zero);
            if (handle.IsInvalid) { throw new Win32Exception(); }
            return handle;
        }

        public static bool IsLink(SafeFileHandle handle) {
            Information information = Read(handle);
            bool folder = (information.Attributes & 0x10u) != 0;
            // A second name of the same file counts as a link too.
            return (information.Attributes & 0x400u) != 0 || (!folder && information.Links > 1);
        }

        private static Information Read(SafeFileHandle handle) {
            Information information;
            if (!GetFileInformationByHandle(handle, out information)) { throw new Win32Exception(); }
            return information;
        }

        // Unlike the calls for named objects this changes nothing but what is open:
        // nothing below a folder, where a link may be, and nothing found by name.
        public static void SetSecurity(SafeFileHandle handle, byte[] descriptor, bool inherits) {
            // The owner and the permissions, kept apart from the folder above or not.
            uint parts = 0x1u | 0x4u | (inherits ? 0x20000000u : 0x80000000u);
            if (!SetKernelObjectSecurity(handle, parts, descriptor)) { throw new Win32Exception(); }
        }

        // Where the opened folder or file really is, without links or 8.3 names.
        public static string FinalPath(SafeFileHandle handle) {
            StringBuilder path = new StringBuilder(32768);
            uint length = GetFinalPathNameByHandleW(handle, path, (uint)path.Capacity, 0);
            if (length == 0 || length >= path.Capacity) { throw new Win32Exception(); }
            string text = path.ToString();
            return text.StartsWith(@"\\?\") && !text.StartsWith(@"\\?\UNC\") ? text.Substring(4) : text;
        }

        // The same path with 8.3 names written out; links in it stay links.
        public static string LongPath(string name) {
            StringBuilder path = new StringBuilder(32768);
            uint length = GetLongPathNameW(name, path, (uint)path.Capacity);
            if (length == 0 || length >= path.Capacity) { throw new Win32Exception(); }
            return path.ToString();
        }
    }
}
'@

function Import-PathHandle {
    if ('Timelens.PathHandle' -as [type]) { return }
    # Windows PowerShell compiles through files in TEMP, which belongs to the
    # signed-in user, and then loads the result into this elevated process. So it
    # compiles in a folder that only administrators can open. LIB is another thing
    # the compiler takes from the user, and an entry that no longer exists would
    # fail the compilation.
    $private = [IO.Path]::Combine([Environment]::GetFolderPath('Windows'), 'Temp', 'Timelens-' + [Guid]::NewGuid().ToString('N'))
    $security = [System.Security.AccessControl.DirectorySecurity]::new()
    $security.SetSecurityDescriptorSddlForm('D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)')
    [void] [IO.Directory]::CreateDirectory($private, $security)
    $previous = @{ TMP = $env:TMP; TEMP = $env:TEMP; LIB = $env:LIB }
    try {
        $env:TMP = $private
        $env:TEMP = $private
        $env:LIB = $null
        Add-Type -TypeDefinition $PathHandleSource
    } finally {
        $env:TMP = $previous.TMP
        $env:TEMP = $previous.TEMP
        $env:LIB = $previous.LIB
        Remove-Item -LiteralPath $private -Recurse -Force -ErrorAction SilentlyContinue
    }
}

# Opens an existing folder, or with -File a file, to change its permissions, or
# throws if any part of the path is a link. The handle on a folder also keeps
# others from adding to it through one they opened before.
function Open-InstallPath([string] $Path, [switch] $File) {
    Import-PathHandle
    $expected = [Timelens.PathHandle]::LongPath($Path)
    # READ_CONTROL, WRITE_DAC, WRITE_OWNER, SYNCHRONIZE and FILE_READ_ATTRIBUTES.
    # With only these a file that is in use opens as well.
    $access = 0x1E0080
    $share = 7
    if (-not $File) {
        # FILE_LIST_DIRECTORY and FILE_TRAVERSE make the sharing count: FILE_SHARE_READ only.
        $access = $access -bor 0x21
        $share = 1
    }
    $handle = [Timelens.PathHandle]::Open($Path, $access, $share, $false)
    try {
        if ([Timelens.PathHandle]::IsLink($handle) -or [Timelens.PathHandle]::FinalPath($handle) -ine $expected) {
            throw "Installation paths cannot pass through links: $Path"
        }
    } catch {
        $handle.Dispose()
        throw
    }
    return $handle
}

# Where a path leads, for comparing it with another: links are followed and 8.3
# names written out as far as the path exists.
function Get-ComparablePath([string] $Path) {
    Import-PathHandle
    $existing = [IO.Path]::GetFullPath($Path).TrimEnd('\')
    $rest = ''
    while (-not (Test-Path -LiteralPath $existing)) {
        $parent = Split-Path -Parent $existing
        if (-not $parent) { return $existing + $rest }
        $rest = '\' + (Split-Path -Leaf $existing) + $rest
        $existing = $parent.TrimEnd('\')
    }
    if ($existing.EndsWith(':')) { $existing += '\' }
    # FILE_READ_ATTRIBUTES, sharing everything.
    $handle = [Timelens.PathHandle]::Open($existing, 0x80, 7, $true)
    try { return [Timelens.PathHandle]::FinalPath($handle).TrimEnd('\') + $rest } finally { $handle.Dispose() }
}

function Test-SameOrInside([string] $Path, [string] $Parent) {
    $inner = Get-ComparablePath $Path
    $outer = Get-ComparablePath $Parent
    return $inner -ieq $outer -or $inner.StartsWith($outer + '\', [StringComparison]::OrdinalIgnoreCase)
}

# Gives what the handle has open to administrators to own, with exactly the
# permissions in $Grants, in SDDL. Grants marked ID stand as inherited ones.
function Set-HandleSecurity($Handle, [string] $Grants, [switch] $Inherits) {
    $flags = if ($Inherits) { 'ARAI' } else { 'P' }
    $descriptor = [System.Security.AccessControl.RawSecurityDescriptor]::new("O:BAD:$flags$Grants")
    $bytes = [byte[]]::new($descriptor.BinaryLength)
    $descriptor.GetBinaryForm($bytes, 0)
    [Timelens.PathHandle]::SetSecurity($Handle, $bytes, $Inherits)
}

# The permissions of an installation directory: full control for SYSTEM and
# administrators, reading and executing for users. The same three as a folder and
# a file in it inherit them.
$InstallGrants = '(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)'
$InheritedFolderGrants = '(A;OICIID;FA;;;SY)(A;OICIID;FA;;;BA)(A;OICIID;0x1200a9;;;BU)'
$InheritedFileGrants = '(A;ID;FA;;;SY)(A;ID;FA;;;BA)(A;ID;0x1200a9;;;BU)'
