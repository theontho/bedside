## Config parsing: numbers out of range saturate (Zig main 8b786d5).

import std/unittest
import ../src/[config]

suite "config":
  test "numbers out of range saturate":
    var cfg = defaultConfig()
    cfg.apply("interval = 1e30\nfsync_seconds = nan\n[retention]\nraw = 999999999y\n1m = -106751991167300\n[plug]\nchannel = -3\ninterval = inf\n")
    check cfg.interval == 3600
    check cfg.fsyncSeconds == 1
    check cfg.plug.channel == 0
    check cfg.plug.interval == high(uint32)
    check cfg.tiers.m1.retention == 0
    expect ConfigError:
      cfg.apply("[retention]\nraw = 999999999999999999")
    cfg.apply("interval = 2.5\nfsync_seconds = 1e10")
    check cfg.interval == 2
    check cfg.fsyncSeconds == high(uint32)
