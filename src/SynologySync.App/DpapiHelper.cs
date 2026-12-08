using System.Runtime.InteropServices;
using System.Text;

namespace SynologySync.App;

/// <summary>Шифрование секретов текущим пользователем Windows через DPAPI (crypt32.dll).</summary>
internal static class DpapiHelper
{
    private const int CryptProtectUiForbidden = 0x1;
    private static readonly byte[] Entropy = Encoding.UTF8.GetBytes("SynologySync.DPAPI.v1");

    public static string? Protect(string? plainText)
    {
        if (string.IsNullOrEmpty(plainText))
            return null;

        var data = Encoding.UTF8.GetBytes(plainText);
        var inBlob = default(DataBlob);
        var entropyBlob = default(DataBlob);
        var outBlob = default(DataBlob);

        try
        {
            inBlob = AllocBlob(data);
            entropyBlob = AllocBlob(Entropy);

            if (!CryptProtectData(ref inBlob, null, ref entropyBlob, nint.Zero, nint.Zero, CryptProtectUiForbidden, out outBlob))
                return null;

            var cipher = new byte[outBlob.cbData];
            Marshal.Copy(outBlob.pbData, cipher, 0, outBlob.cbData);
            return Convert.ToBase64String(cipher);
        }
        finally
        {
            Array.Clear(data);
            FreeInputBlob(ref inBlob);
            FreeInputBlob(ref entropyBlob);
            if (outBlob.pbData != nint.Zero)
                LocalFree(outBlob.pbData);
        }
    }

    public static string Unprotect(string? base64Cipher)
    {
        if (string.IsNullOrWhiteSpace(base64Cipher))
            return "";

        byte[] cipher;
        try
        {
            cipher = Convert.FromBase64String(base64Cipher);
        }
        catch
        {
            return "";
        }

        var inBlob = default(DataBlob);
        var entropyBlob = default(DataBlob);
        var outBlob = default(DataBlob);

        try
        {
            inBlob = AllocBlob(cipher);
            entropyBlob = AllocBlob(Entropy);

            if (!CryptUnprotectData(ref inBlob, nint.Zero, ref entropyBlob, nint.Zero, nint.Zero, CryptProtectUiForbidden, out outBlob))
                return "";

            var plain = new byte[outBlob.cbData];
            Marshal.Copy(outBlob.pbData, plain, 0, outBlob.cbData);
            try
            {
                return Encoding.UTF8.GetString(plain);
            }
            finally
            {
                Array.Clear(plain);
            }
        }
        catch
        {
            return "";
        }
        finally
        {
            FreeInputBlob(ref inBlob);
            FreeInputBlob(ref entropyBlob);
            if (outBlob.pbData != nint.Zero)
                LocalFree(outBlob.pbData);
        }
    }

    private static DataBlob AllocBlob(byte[] bytes)
    {
        var ptr = Marshal.AllocHGlobal(bytes.Length);
        Marshal.Copy(bytes, 0, ptr, bytes.Length);
        return new DataBlob { cbData = bytes.Length, pbData = ptr };
    }

    private static void FreeInputBlob(ref DataBlob blob)
    {
        if (blob.pbData == nint.Zero) return;
        Marshal.FreeHGlobal(blob.pbData);
        blob.pbData = nint.Zero;
        blob.cbData = 0;
    }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct DataBlob
    {
        public int cbData;
        public nint pbData;
    }

    [DllImport("crypt32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool CryptProtectData(
        ref DataBlob pDataIn,
        string? szDataDescr,
        ref DataBlob pOptionalEntropy,
        nint pvReserved,
        nint pPromptStruct,
        int dwFlags,
        out DataBlob pDataOut);

    [DllImport("crypt32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool CryptUnprotectData(
        ref DataBlob pDataIn,
        nint ppszDataDescr,
        ref DataBlob pOptionalEntropy,
        nint pvReserved,
        nint pPromptStruct,
        int dwFlags,
        out DataBlob pDataOut);

    [DllImport("kernel32.dll")]
    private static extern nint LocalFree(nint hMem);
}
