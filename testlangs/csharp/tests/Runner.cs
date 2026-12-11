// A self-contained unit test runner: every public static method marked
// [Test] in namespace Vitals.Tests runs; `dotnet run --project tests [filter]`.
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Reflection;

namespace Vitals.Tests;

[AttributeUsage(AttributeTargets.Method)]
public sealed class TestAttribute : Attribute { }

public sealed class TestFailure : Exception
{
    public TestFailure(string m) : base(m) { }
}

public static class T
{
    public static void Eq<TV>(TV expected, TV actual, string what = "")
    {
        if (!EqualityComparer<TV>.Default.Equals(expected, actual))
            throw new TestFailure($"{what} expected <{Show(expected)}> got <{Show(actual)}>");
    }
    static string Show<TV>(TV v) => v is string s ? s.Replace("\n", "\\n").Replace("\x1b", "\\e") : v?.ToString() ?? "null";
    public static void SeqEq<TV>(IReadOnlyList<TV> expected, IReadOnlyList<TV> actual, string what = "")
    {
        if (expected.Count != actual.Count) throw new TestFailure($"{what} length expected {expected.Count} got {actual.Count}");
        for (int i = 0; i < expected.Count; i++)
            if (!EqualityComparer<TV>.Default.Equals(expected[i], actual[i]))
                throw new TestFailure($"{what} [{i}] expected <{Show(expected[i])}> got <{Show(actual[i])}>");
    }
    public static void True(bool c, string what = "condition") { if (!c) throw new TestFailure(what + " is false"); }
    public static void False(bool c, string what = "condition") { if (c) throw new TestFailure(what + " is true"); }
    public static void Near(double expected, double actual, double tol, string what = "")
    {
        if (!(Math.Abs(expected - actual) <= tol)) throw new TestFailure($"{what} expected {expected} ± {tol} got {actual}");
    }
    /// Expect a ZErr with this name.
    public static void Throws(string name, Action a)
    {
        try { a(); }
        catch (ZErr e)
        {
            if (e.Name != name) throw new TestFailure($"expected error {name}, got {e.Name}");
            return;
        }
        throw new TestFailure($"expected error {name}, got none");
    }
    public static void Throws<TE>(Action a) where TE : Exception
    {
        try { a(); }
        catch (TE) { return; }
        throw new TestFailure($"expected {typeof(TE).Name}, got none");
    }
}

public static class Runner
{
    public static int Main(string[] args)
    {
        string? filter = args.Length > 0 ? args[0] : null;
        int pass = 0, fail = 0;
        var sw = Stopwatch.StartNew();
        var types = new List<Type>(typeof(Runner).Assembly.GetTypes());
        types.Sort((a, b) => string.CompareOrdinal(a.FullName, b.FullName));
        foreach (var t in types)
        {
            if (t.Namespace != "Vitals.Tests") continue;
            foreach (var m in t.GetMethods(BindingFlags.Public | BindingFlags.Static))
            {
                if (m.GetCustomAttribute<TestAttribute>() == null) continue;
                string name = t.Name + "." + m.Name;
                if (filter != null && !name.Contains(filter, StringComparison.Ordinal)) continue;
                try
                {
                    m.Invoke(null, null);
                    pass++;
                }
                catch (TargetInvocationException e)
                {
                    fail++;
                    var ie = e.InnerException!;
                    Console.Error.WriteLine($"FAIL {name}: {ie.GetType().Name}: {ie.Message}");
                    Console.Error.WriteLine(ie.StackTrace);
                }
            }
        }
        Console.WriteLine($"{pass} passed, {fail} failed ({sw.ElapsedMilliseconds} ms)");
        return fail == 0 ? 0 : 1;
    }
}
