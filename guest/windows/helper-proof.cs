// How each end of a connection to one of the viewer's helpers shows the other it has the key of the
// helper's start, which neither sends, as helper-link.ps1 says: the helper's nonce, the caller's nonce
// and proof, the helper's proof. The files helper (files.ps1) and app windows (app-windows.ps1) each
// compile this with their own C#, so its usings are inside the namespace. C# 5, as the compiler that
// ships with Windows speaks no more.
namespace Guesthouse
{
    using System;
    using System.IO;
    using System.Security.Cryptography;
    using System.Text;

    public static class HelperProof {
        public static string Nonce() {
            byte[] bytes = new byte[16];
            using (RandomNumberGenerator random = RandomNumberGenerator.Create()) random.GetBytes(bytes);
            return Hex(bytes);
        }

        public static string Of(string key, string text) {
            using (HMACSHA256 mac = new HMACSHA256(Encoding.UTF8.GetBytes(key))) return Hex(mac.ComputeHash(Encoding.UTF8.GetBytes(text)));
        }

        static string Hex(byte[] bytes) { return BitConverter.ToString(bytes).Replace("-", "").ToLowerInvariant(); }

        // Compared in a time that doesn't tell how much of it was right.
        static bool Same(string one, string other) {
            if (one == null || other == null || one.Length != other.Length) return false;
            int differ = 0;
            for (int i = 0; i < one.Length; i++) differ |= one[i] ^ other[i];
            return differ == 0;
        }

        // The helper's end of a connection it took: what the caller said after its proof, once each end
        // has shown the other it has the key; null otherwise.
        public static string[] Answer(Stream stream, string key, Func<string> readLine) {
            string mine = Nonce();
            byte[] first = Encoding.ASCII.GetBytes(mine + "\n");
            stream.Write(first, 0, first.Length);
            string line = readLine();
            if (line == null) return null;
            string[] words = line.Split(' ');
            if (words.Length < 2 || words[0].Length != 32 || !Same(words[1], Of(key, "caller " + mine + " " + words[0]))) return null;
            byte[] proof = Encoding.ASCII.GetBytes(Of(key, "helper " + words[0] + " " + mine) + "\n");
            stream.Write(proof, 0, proof.Length);
            string[] more = new string[words.Length - 2];
            Array.Copy(words, 2, more, 0, more.Length);
            return more;
        }
    }
}
