//go:build darwin

package collect

/*
#include "macos_darwin.h"
*/
import "C"

import (
	"encoding/binary"

	"vitals/internal/codec"
	"vitals/internal/sensors"
	"vitals/internal/series"
	"vitals/internal/sys"
)

const macMaxFans = 4

type macFan struct {
	info         [2]C.uint32_t
	id           uint32
	max, min     float64
	maxOk, minOk bool
	last         float64
	lastOk       bool
}

// smcKey is an SMC key in the sensors panel (enumerated on the first request).
type smcKey struct {
	key         uint32
	info        [2]C.uint32_t
	group, what string
	value       float64
	ok          bool
	rail        bool // P/V/I (8 per refresh) or a temperature (40 per refresh)
}

func (m *Mac) smcValue(key uint32, info [2]C.uint32_t) (float64, bool) {
	var v C.double
	if C.vg_smc_value(m.smc, C.uint32_t(key), info[0], info[1], &v) != 0 {
		return 0, false
	}
	return float64(v), true
}

func (m *Mac) smcInfo(key uint32) ([2]C.uint32_t, bool) {
	var sz, ty C.uint32_t
	if C.vg_smc_keyinfo(m.smc, C.uint32_t(key), &sz, &ty) != 0 {
		return [2]C.uint32_t{}, false
	}
	return [2]C.uint32_t{sz, ty}, true
}

// initFans finds the SMC fans: F<n>Ac (actual rpm), F<n>Mx / F<n>Mn (limits).
func (m *Mac) initFans() {
	if !m.hasSmc {
		return
	}
	n := 0
	if inf, ok := m.smcInfo(fourcc("FNum")); ok {
		if v, ok := m.smcValue(fourcc("FNum"), inf); ok {
			n = sys.ClampInt(v, macMaxFans)
		}
	}
	for i := 0; i < min(n, macMaxFans); i++ {
		key := fourcc("F" + sys.Itoa(int64(i)) + "Ac")
		inf, ok := m.smcInfo(key)
		if !ok || C.vg_smc_numeric(inf[0], inf[1]) == 0 {
			continue
		}
		f := macFan{info: inf, id: m.reg.Addf(1, "fan.%d", len(m.fans))}
		for j, ch := range []string{"x", "n"} {
			lk := fourcc("F" + sys.Itoa(int64(i)) + "M" + ch)
			li, ok := m.smcInfo(lk)
			if !ok {
				continue
			}
			v, vok := m.smcValue(lk, li)
			if j == 0 {
				f.max, f.maxOk = v, vok
			} else {
				f.min, f.minOk = v, vok
			}
		}
		m.fans = append(m.fans, f)
	}
}

func (m *Mac) readFans() {
	if !m.hasSmc {
		return
	}
	for k := range m.fans {
		v, ok := m.smcValue(fourcc("F"+sys.Itoa(int64(k))+"Ac"), m.fans[k].info)
		m.fans[k].last, m.fans[k].lastOk = v, ok && v >= 0 && v < 30000
	}
}

func (m *Mac) battDetails() (C.vg_batt, bool) {
	var b C.vg_batt
	if m.batt == 0 {
		return b, false
	}
	C.vg_battery_details(m.batt, &b)
	return b, true
}

func bhas(b *C.vg_batt, i int) bool    { return uint32(b.has)&(1<<i) != 0 }
func bval(b *C.vg_batt, i int) float64 { return float64(int64(b.v[i])) }
func bopt(b *C.vg_batt, i int) sensors.Opt {
	if bhas(b, i) {
		return sensors.Some(bval(b, i))
	}
	return sensors.Opt{}
}

// batteryWatts is battery power: + charging, - discharging (Voltage mV x
// Amperage mA).
func (m *Mac) batteryWatts() (float64, bool) {
	b, ok := m.battDetails()
	if !ok || !bhas(&b, 0) || !bhas(&b, 1) {
		return 0, false
	}
	return bval(&b, 0) * bval(&b, 1) / 1e6, true
}

func (m *Mac) battery(s *series.Sample) (sensors.Battery, bool) {
	b, ok := m.battDetails()
	if !ok {
		return sensors.Battery{}, false
	}
	var o sensors.Battery
	if bhas(&b, 9) && bhas(&b, 10) && bval(&b, 10) > 0 {
		o.Pct = sensors.Some(100 * bval(&b, 9) / bval(&b, 10))
	}
	o.Cycles = bopt(&b, 2)
	o.DesignCycle = bopt(&b, 3)
	if bhas(&b, 0) {
		o.Volts = sensors.Some(bval(&b, 0) / 1000)
	}
	if bhas(&b, 1) {
		o.Amps = sensors.Some(bval(&b, 1) / 1000)
	}
	if o.Volts.Ok && o.Amps.Ok {
		o.Watts = sensors.Some(o.Volts.V * o.Amps.V)
	}
	flag := func(i int) bool { return bhas(&b, i) && bval(&b, i) != 0 }
	ext, charging, full := flag(11), flag(6), flag(7)
	switch {
	case charging:
		o.State = "charging"
	case full:
		o.State = "full"
	case ext:
		o.State = "on AC, not charging"
	default:
		o.State = "discharging"
	}
	mi := -1
	if charging {
		mi = 5
	} else if !ext {
		mi = 4
	}
	if mi >= 0 && bhas(&b, mi) {
		if t := bval(&b, mi); t > 0 && t < 65535 {
			o.Minutes = sensors.Some(t)
		}
	}
	o.DesignMah = bopt(&b, 12)
	o.FullMah = bopt(&b, 13)
	if bhas(&b, 12) && bhas(&b, 13) && bval(&b, 12) > 0 {
		o.Health = sensors.Some(100 * bval(&b, 13) / bval(&b, 12))
	}
	if ext {
		o.AdapterW = bopt(&b, 14)
	}
	// Intel Macs report Temperature in 0.01 C; Apple Silicon has the gas
	// gauge sensor
	if bhas(&b, 8) {
		o.Temp = sensors.Some(bval(&b, 8) / 100)
	} else if v := s.Get(m.id.t[3]); v != codec.Missing {
		o.Temp = sensors.Some(float64(v))
	}
	return o, true
}

// enumerateSmc lists every SMC temperature, power, voltage and current key,
// once (about 0.4 s on an M1 Pro: 2000+ keys, one call each).
func (m *Mac) enumerateSmc() {
	m.smcEnumerated = true
	if !m.hasSmc {
		return
	}
	n := uint32(C.vg_smc_keycount(m.smc))
	for i := uint32(0); i < n && i < 8192; i++ {
		var key C.uint32_t
		if C.vg_smc_keyat(m.smc, C.uint32_t(i), &key) != 0 {
			continue
		}
		var kb [4]byte
		binary.BigEndian.PutUint32(kb[:], uint32(key))
		grp, what, ok := sensors.SmcGroup(string(kb[:]))
		if !ok {
			continue
		}
		inf, ok := m.smcInfo(uint32(key))
		if !ok || C.vg_smc_numeric(inf[0], inf[1]) == 0 {
			continue
		}
		v, ok := m.smcValue(uint32(key), inf)
		if !ok || !sensors.SmcPlausible(kb[0], v) {
			continue
		}
		m.smcList = append(m.smcList, smcKey{key: uint32(key), info: inf, group: grp, what: what, value: v, ok: true, rail: kb[0] != 'T'})
	}
	m.smcTempsNs = sys.MonoNs()
}

// SensorList is the sensors panel (see docs/PROTOCOL.md, N). Each refresh
// (at most every 4 s) re-reads a slice of the SMC keys in turn: 40
// temperatures and 8 rails, about 4 ms.
func (m *Mac) SensorList(out *codec.Buf, s *series.Sample) {
	if !m.smcEnumerated {
		m.enumerateSmc()
	}
	now := sys.MonoNs()
	if now-min(now, m.smcTempsNs) >= 4e9 {
		m.smcTempsNs = now
		if m.hasSmc {
			n := len(m.smcList)
			temps, rails := 0, 0
			for i := 0; i < n && temps < 40; i++ {
				m.smcTcur = (m.smcTcur + 1) % n
				k := &m.smcList[m.smcTcur]
				if k.rail {
					continue
				}
				k.value, k.ok = m.smcValue(k.key, k.info)
				temps++
			}
			for i := 0; i < n && rails < 8; i++ {
				m.smcRcur = (m.smcRcur + 1) % n
				k := &m.smcList[m.smcRcur]
				if !k.rail {
					continue
				}
				k.value, k.ok = m.smcValue(k.key, k.info)
				rails++
			}
		}
	}
	for _, k := range m.smcList {
		var kb [4]byte
		binary.BigEndian.PutUint32(kb[:], k.key)
		label := string(kb[:])
		if k.what != "" {
			label = k.what + " " + label
		}
		unit := "A"
		switch kb[0] {
		case 'T':
			unit = "C"
		case 'P':
			unit = "W"
		case 'V':
			unit = "V"
		}
		var v sensors.Opt
		if k.ok && sensors.SmcPlausible(kb[0], k.value) {
			v = sensors.Some(k.value)
		}
		sensors.WriteRow(out, k.group, label, unit, v, sensors.Opt{})
	}
	for k, f := range m.fans {
		var v, mx sensors.Opt
		if f.lastOk {
			v = sensors.Some(f.last)
		}
		if f.maxOk {
			mx = sensors.Some(f.max)
		}
		sensors.WriteRow(out, "fans", "Fan "+sys.Itoa(int64(k+1)), "rpm", v, mx)
	}
	if b, ok := m.battery(s); ok {
		b.Write(out)
	}
}
