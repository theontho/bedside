// Colours and options for the btop-style view, read from the user's btop
// setup (btheme.zig): btop.conf names a theme (color_theme), and theme files
// hold theme[key]="#rrggbb" lines. "Default" is btop's built-in palette.
#import "VTGraph.h"

NS_ASSUME_NONNULL_BEGIN

typedef struct {
    VTInk main_bg, main_fg, title, hi_fg, inactive_fg, graph_text, meter_bg, div_line;
    VTInk cpu_box, mem_box, net_box, proc_box;
    VTGrad temp, cpu, free, cached, available, used, download, upload, process;
} VTTheme;

// btop.conf options this view follows
typedef struct {
    bool background, rounded, single_graph, invert_lower, coretemp, cpu_freq, battery, battery_watts, net_sync,
        swap_disk, io_stat, uptime;
    uint32_t update_ms;
} VTBOpts;

extern const VTTheme vt_default_theme;
extern VTTheme vt_theme;  // the theme in use
extern VTBOpts vt_bopts;  // btop.conf options in use
extern NSString *VTThemeSource; // "Default" or the theme file read

VTBOpts VTBOptsDefault(void);
// "#rrggbb", "#gg" (grey) or "r g b"; NO for anything else.
BOOL VTParseColor(const char *v, size_t n, VTInk *out);
void VTParseTheme(VTTheme *t, const char *text, size_t len);
// Fills o; returns color_theme or nil.
NSString *_Nullable VTParseBtopConf(VTBOpts *o, const char *text, size_t len);
// Load btop.conf and its theme; override (config btop_theme) wins when set.
void VTLoadBtopTheme(NSString *_Nullable override);

NS_ASSUME_NONNULL_END
