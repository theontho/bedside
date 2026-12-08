// Command-line splitting: options anywhere, then the command and its
// positional arguments. Mirrors splitArgs in testlangs/zig/src/main.zig.

const WITH_VALUE = ["--by", "--config", "--data", "--dump", "--dump-ansi", "--host", "--interval", "--keys", "--metrics", "--since", "--sleep-ms", "--socket", "--step", "--style", "--privacy", "--scroll", "--until", "--zoom", "-n"];
const FLAGS = ["--jobs", "--json", "--wall", "--csv", "--fleet", "--no-mouse"];

export class UnknownOption extends Error {
  constructor(public index: number) {
    super("UnknownOption");
  }
}

/** The positional words of `list` (command, then its arguments), skipping
 * options and their values. UnknownOption for an option that is not known;
 * positionals past `max` are dropped. */
export function splitArgs(list: string[], max = 8): string[] {
  const out: string[] = [];
  for (let i = 0; i < list.length; i++) {
    const x = list[i]!;
    if (x.length < 2 || x[0] !== "-") {
      if (out.length < max) out.push(x);
      continue;
    }
    const eq = x.indexOf("=");
    const name = eq >= 0 ? x.slice(0, eq) : x;
    let known = false;
    if (WITH_VALUE.includes(name)) {
      known = true;
      if (name.length === x.length) i++; // skip its value
    }
    if (FLAGS.includes(x)) known = true;
    if (!known) throw new UnknownOption(i);
  }
  return out;
}
