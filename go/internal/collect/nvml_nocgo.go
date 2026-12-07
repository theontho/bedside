//go:build linux && !cgo

package collect

// Nvml without cgo: NVML needs dlopen, so a CGO_ENABLED=0 build reports no
// NVIDIA GPU.
type Nvml struct{}

func loadNvml() *Nvml                          { return nil }
func (nv *Nvml) N() int                        { return 0 }
func (nv *Nvml) DevName(i int) string          { return "" }
func (nv *Nvml) Read(i int, slow bool) NvStats { return NvStats{} }
func (nv *Nvml) Processes(i int) []NvProc      { return nil }
func (nv *Nvml) ProcessUtil(i int) []NvPutil   { return nil }
