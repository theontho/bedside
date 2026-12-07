import ../src/[sys, codec, series, store, config, proto]
var r = newRegistry()
discard r.add("cpu", 10)
var c = defaultConfig()
c.apply("price_per_kwh = 0.55   # USD\nbaseline_watts = 25\n[retention]\nraw = \"14d\"\n1m = 365\n[api]\nlisten = [\"100.64.0.1:7777\", \"127.0.0.1:7778\"]\n[hosts]\ngpu-box = \"100.64.0.1:7777\"\nnas = \"nas.example:7777\"\n")
doAssert c.pricePerKwh == 0.55 and c.tiers.m1.retention == 365*86400 and c.listen.len == 2 and c.hosts[1].name == "nas"
var res = newResult(["cpu", "mem.used"], 1000, 1060, 10, "raw")
res.series[0].scale = 10
res.series[0].aggs[0].addRaw(55)
res.series[0].aggs[0].addRaw(65)
var b: string
encodeResult(b, res)
let f = decodeResult(b.toOpenArray(5, b.len - 1))
doAssert f.nb == 6 and f.tier == "raw" and f.series[0].b[0].avg == 60 and f.series[0].b[1].avg == NONE
echo "ok"
