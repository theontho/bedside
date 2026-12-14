//! Answers captured read-only from real daemons (bedside 0.4.0dev,
//! 2026-12-12) for the TUI's tests: `t` (listening sockets) from a Mac
//! (macOS, the root helper) and gpu-box (Linux, an NVIDIA GPU, the daemon
//! not root).

pub const MAC_PORTS: &str = r#"t=1797131828
complete=1
unreadable=0
source=helper

tcp	0.0.0.0	22	1	0	0	launchd	/sbin/launchd
tcp	::	22	1	0	0	launchd	/sbin/launchd
tcp	0.0.0.0	80	77485	1	501	Python	/opt/homebrew/Cellar/python@3.14/3.14.10/Frameworks/Python.framework/Versions/3.14/Resources/Python.app/Contents/MacOS/Python /Users/mac/src/homebase/hub.py --catalog /Users/mac/src/homebase/catalog.json serve
tcp	::	80	77485	1	501	Python	/opt/homebrew/Cellar/python@3.14/3.14.10/Frameworks/Python.framework/Versions/3.14/Resources/Python.app/Contents/MacOS/Python /Users/mac/src/homebase/hub.py --catalog /Users/mac/src/homebase/catalog.json serve
tcp	0.0.0.0	88	413	1	0	kdc	/System/Library/PrivateFrameworks/Heimdal.framework/Helpers/kdc
tcp	::	88	413	1	0	kdc	/System/Library/PrivateFrameworks/Heimdal.framework/Helpers/kdc
tcp	0.0.0.0	445	1	0	0	launchd	/sbin/launchd
tcp	::	445	1	0	0	launchd	/sbin/launchd
tcp	100.103.80.104	2708	84874	1	0	io.tailscale.ipn.macsys.network	/Library/SystemExtensions/6CFE9A61-D63C-4765-A913-31E383A0C27F/io.tailscale.ipn.macsys.network-extension.systemextension/Contents/MacOS/io.tailscale.ipn.macsys.network-extension
tcp	fd7a:115c:a1e0::cf39:5068	2708	84874	1	0	io.tailscale.ipn.macsys.network	/Library/SystemExtensions/6CFE9A61-D63C-4765-A913-31E383A0C27F/io.tailscale.ipn.macsys.network-extension.systemextension/Contents/MacOS/io.tailscale.ipn.macsys.network-extension
tcp	0.0.0.0	5000	77489	1	501	ControlCenter	/System/Library/CoreServices/ControlCenter.app/Contents/MacOS/ControlCenter
tcp	::	5000	77489	1	501	ControlCenter	/System/Library/CoreServices/ControlCenter.app/Contents/MacOS/ControlCenter
tcp	0.0.0.0	7000	77489	1	501	ControlCenter	/System/Library/CoreServices/ControlCenter.app/Contents/MacOS/ControlCenter
tcp	::	7000	77489	1	501	ControlCenter	/System/Library/CoreServices/ControlCenter.app/Contents/MacOS/ControlCenter
tcp	127.0.0.1	7265	21201	21190	501	node	Raycast Backend    
tcp	::	7443	74011	1	501	sheprd-remote-control	/Users/mac/Library/Caches/mbx/targets/v1/3f240a84334c34926de9366d3e5988b3117aadb35133fd2aa73de350920fecef/debug/Sheprd.app/Contents/MacOS/sheprd-remote-control serve --state-dir /Users/mac/.local/state/herdr/gpui/remote --port 7443 --bind all --privacy excerpt --device-idle-days 30 --relay https://sfo3.relay.sheprd.org --relay-pin CwavFJ088phCb422oqSczCoLrBYTe4rOm1L5pvaSmj4 --herdr-socket /Users/mac/.config/herdr/herdr-client.sock --chat-dir /Users/mac/.local/state/herdr/acp --core-socket /Users/mac/.local/
tcp	100.103.80.104	7777	62119	1	501	bedside	/Users/mac/.local/bin/bedside daemon
tcp	127.0.0.1	8021	1	0	0	launchd	/sbin/launchd
tcp	::1	8021	1	0	0	launchd	/sbin/launchd
tcp	100.103.80.104	8765	84874	1	0	io.tailscale.ipn.macsys.network	/Library/SystemExtensions/6CFE9A61-D63C-4765-A913-31E383A0C27F/io.tailscale.ipn.macsys.network-extension.systemextension/Contents/MacOS/io.tailscale.ipn.macsys.network-extension
tcp	127.0.0.1	8765	92616	1	501	Python	/opt/homebrew/Cellar/python@3.15/3.15.2/Frameworks/Python.framework/Versions/3.15/Resources/Python.app/Contents/MacOS/Python -m http.server 8765 --bind 127.0.0.1 --directory site
tcp	fd7a:115c:a1e0::cf39:5068	8765	84874	1	0	io.tailscale.ipn.macsys.network	/Library/SystemExtensions/6CFE9A61-D63C-4765-A913-31E383A0C27F/io.tailscale.ipn.macsys.network-extension.systemextension/Contents/MacOS/io.tailscale.ipn.macsys.network-extension
tcp	0.0.0.0	8790	77485	1	501	Python	/opt/homebrew/Cellar/python@3.14/3.14.10/Frameworks/Python.framework/Versions/3.14/Resources/Python.app/Contents/MacOS/Python /Users/mac/src/homebase/hub.py --catalog /Users/mac/src/homebase/catalog.json serve
tcp	::	8790	77485	1	501	Python	/opt/homebrew/Cellar/python@3.14/3.14.10/Frameworks/Python.framework/Versions/3.14/Resources/Python.app/Contents/MacOS/Python /Users/mac/src/homebase/hub.py --catalog /Users/mac/src/homebase/catalog.json serve
tcp	100.103.80.104	8841	84874	1	0	io.tailscale.ipn.macsys.network	/Library/SystemExtensions/6CFE9A61-D63C-4765-A913-31E383A0C27F/io.tailscale.ipn.macsys.network-extension.systemextension/Contents/MacOS/io.tailscale.ipn.macsys.network-extension
tcp	fd7a:115c:a1e0::cf39:5068	8841	84874	1	0	io.tailscale.ipn.macsys.network	/Library/SystemExtensions/6CFE9A61-D63C-4765-A913-31E383A0C27F/io.tailscale.ipn.macsys.network-extension.systemextension/Contents/MacOS/io.tailscale.ipn.macsys.network-extension
tcp	::	8852	77481	1	501	Python	/opt/homebrew/Cellar/python@3.12/3.12.16/Frameworks/Python.framework/Versions/3.12/Resources/Python.app/Contents/MacOS/Python /Users/mac/src/photo-age-dating/server.py --port 8852 --allow-host mahyar-pro-14 --allow-host mahyar-pro-14.taile584c3.ts.net --allow-host 100.103.80.104 --allow-host fd7a:115c:a1e0::cf39:5068
tcp	127.0.0.1	32222	71011	1	501	OrbStack Helper	/Applications/OrbStack.app/Contents/Frameworks/OrbStack Helper.app/Contents/MacOS/OrbStack Helper vmgr -build-id macho:f05617e057d83e1c951ceb158b6406f3 -handoff
tcp	::1	32222	71011	1	501	OrbStack Helper	/Applications/OrbStack.app/Contents/Frameworks/OrbStack Helper.app/Contents/MacOS/OrbStack Helper vmgr -build-id macho:f05617e057d83e1c951ceb158b6406f3 -handoff
tcp	0.0.0.0	45193	84874	1	0	io.tailscale.ipn.macsys.network	/Library/SystemExtensions/6CFE9A61-D63C-4765-A913-31E383A0C27F/io.tailscale.ipn.macsys.network-extension.systemextension/Contents/MacOS/io.tailscale.ipn.macsys.network-extension
tcp	::	45875	84874	1	0	io.tailscale.ipn.macsys.network	/Library/SystemExtensions/6CFE9A61-D63C-4765-A913-31E383A0C27F/io.tailscale.ipn.macsys.network-extension.systemextension/Contents/MacOS/io.tailscale.ipn.macsys.network-extension
tcp	127.0.0.1	47911	7279	1	501	bedside	/private/tmp/claude-501/s/573035761257/scratchpad/proto4/v030-target/release/bedside daemon --interval 1 --config /private/tmp/claude-501/s/573035761257/scratchpad/proto4/man/d2/config.toml --data /private/tmp/claude-501/s/573035761257/scratchpad/proto4/man/d2/data --socket /private/tmp/claude-501/s/573035761257/scratchpad/proto4/man/d2/sock
tcp	127.0.0.1	49050	37447	1	0	ArqAgent	/Applications/Arq.app/Contents/Resources/ArqAgent.app/Contents/MacOS/ArqAgent
tcp	::1	49050	37447	1	0	ArqAgent	/Applications/Arq.app/Contents/Resources/ArqAgent.app/Contents/MacOS/ArqAgent
tcp	127.0.0.1	49051	37447	1	0	ArqAgent	/Applications/Arq.app/Contents/Resources/ArqAgent.app/Contents/MacOS/ArqAgent
tcp	127.0.0.1	50762	61154	1	501	Brave Browser	/Applications/Brave Browser.app/Contents/MacOS/Brave Browser
tcp	::	51073	77530	1	501	rapportd	/usr/libexec/rapportd
tcp	::	51074	77530	1	501	rapportd	/usr/libexec/rapportd
tcp	127.0.0.1	52887	78021	96775	501	2.1.346	claude --dangerously-skip-permissions --resume 8b21df35-adab-4c51-94d6-5c47dd678e10
tcp	127.0.0.1	57588	84874	1	0	io.tailscale.ipn.macsys.network	/Library/SystemExtensions/6CFE9A61-D63C-4765-A913-31E383A0C27F/io.tailscale.ipn.macsys.network-extension.systemextension/Contents/MacOS/io.tailscale.ipn.macsys.network-extension
tcp	127.0.0.1	58879	46924	46432	501	2.1.346	claude --dangerously-skip-permissions
tcp	0.0.0.0	60430	77530	1	501	rapportd	/usr/libexec/rapportd
tcp	::	60430	77530	1	501	rapportd	/usr/libexec/rapportd
tcp	127.0.0.1	60478	94452	63514	501	2.1.346	claude --dangerously-skip-permissions
tcp	127.0.0.1	64305	71011	1	501	OrbStack Helper	/Applications/OrbStack.app/Contents/Frameworks/OrbStack Helper.app/Contents/MacOS/OrbStack Helper vmgr -build-id macho:f05617e057d83e1c951ceb158b6406f3 -handoff
udp	127.139.177.194	53	50097	1	0	mullvad-daemon	/Applications/Mullvad VPN.app/Contents/Resources/mullvad-daemon -vv
udp	0.0.0.0	88	413	1	0	kdc	/System/Library/PrivateFrameworks/Heimdal.framework/Helpers/kdc
udp	::	88	413	1	0	kdc	/System/Library/PrivateFrameworks/Heimdal.framework/Helpers/kdc
udp	0.0.0.0	137	1	0	0	launchd	/sbin/launchd
udp	0.0.0.0	137	9200	1	222	netbiosd	/usr/sbin/netbiosd
udp	0.0.0.0	138	1	0	0	launchd	/sbin/launchd
udp	0.0.0.0	138	9200	1	222	netbiosd	/usr/sbin/netbiosd
udp	::	547	71057	1	4294967294	dhcp6d	/usr/libexec/dhcp6d
udp	0.0.0.0	3722	77530	1	501	rapportd	/usr/libexec/rapportd
udp	::	3722	13701	1	501	remotepairingd	/Library/Apple/System/Library/PrivateFrameworks/RemotePairing.framework/Versions/A/XPCServices/remotepairingd.xpc/Contents/MacOS/remotepairingd
udp	::	3722	77530	1	501	rapportd	/usr/libexec/rapportd
udp	0.0.0.0	5353	478	1	65	mDNSResponder	/usr/sbin/mDNSResponder
udp	0.0.0.0	5353	61161	61154	501	Brave Browser Helper (Aperitif)	/Applications/Brave Browser.app/Contents/Frameworks/Brave Browser Framework.framework/Versions/159.1.101.63/Helpers/Brave Browser Helper (Aperitif).app/Contents/MacOS/Brave Browser Helper (Aperitif) --type=utility --utility-sub-type=network.mojom.NetworkService --lang=en-US --service-sandbox-type=network --metrics-client-id=e980f2c1-c12d-4973-9fc4-0c82c3857deb --start-stack-profiler --shared-files --metrics-shmem-handle=1752395122,r,10820737156219811106,6022822186170247423,524288 --field-trial-handle=171837
udp	::	5353	478	1	65	mDNSResponder	/usr/sbin/mDNSResponder
udp	::	5353	61161	61154	501	Brave Browser Helper (Aperitif)	/Applications/Brave Browser.app/Contents/Frameworks/Brave Browser Framework.framework/Versions/159.1.101.63/Helpers/Brave Browser Helper (Aperitif).app/Contents/MacOS/Brave Browser Helper (Aperitif) --type=utility --utility-sub-type=network.mojom.NetworkService --lang=en-US --service-sandbox-type=network --metrics-client-id=e980f2c1-c12d-4973-9fc4-0c82c3857deb --start-stack-profiler --shared-files --metrics-shmem-handle=1752395122,r,10820737156219811106,6022822186170247423,524288 --field-trial-handle=171837
udp	0.0.0.0	41641	84874	1	0	io.tailscale.ipn.macsys.network	/Library/SystemExtensions/6CFE9A61-D63C-4765-A913-31E383A0C27F/io.tailscale.ipn.macsys.network-extension.systemextension/Contents/MacOS/io.tailscale.ipn.macsys.network-extension
udp	::	41641	84874	1	0	io.tailscale.ipn.macsys.network	/Library/SystemExtensions/6CFE9A61-D63C-4765-A913-31E383A0C27F/io.tailscale.ipn.macsys.network-extension.systemextension/Contents/MacOS/io.tailscale.ipn.macsys.network-extension
udp	::	49887	77884	1	501	rex	/Users/mac/Library/Application Support/com.superlogical.rex/RexServer/Versions/Current/Rex Server.app/Contents/MacOS/rex server run --listen unix:///Users/mac/Library/Application%20Support/rex/server.sock --websocket-origin-pattern https://rex.superlogical.com --log-max-size 50MiB --max-sessions 64 --max-blocks 1024 --max-windows 64 --max-panes 64 --log-format text
udp	0.0.0.0	52270	79737	1	501	WeatherWidget	/System/Applications/Weather.app/Contents/PlugIns/WeatherWidget.appex/Contents/MacOS/WeatherWidget -BSServiceDomains {"XPCService":{"Services":{"MainService":{}}}} -LaunchArguments eyJzZXJ2aWNlTmFtZSI6ImNvbS5hcHBsZS53ZWF0aGVyLndpZGdldCIsInR5cGUiOjEsImVuaGFuY2VkU2VjdXJpdHkiOmZhbHNlfQ==
udp	::	54692	77598	1	501	homed	/System/Library/PrivateFrameworks/HomeKitDaemon.framework/Support/homed
udp	::	56070	77543	1	501	replicatord	/System/Library/PrivateFrameworks/ReplicatorCore.framework/Support/replicatord
udp	0.0.0.0	57509	77884	1	501	rex	/Users/mac/Library/Application Support/com.superlogical.rex/RexServer/Versions/Current/Rex Server.app/Contents/MacOS/rex server run --listen unix:///Users/mac/Library/Application%20Support/rex/server.sock --websocket-origin-pattern https://rex.superlogical.com --log-max-size 50MiB --max-sessions 64 --max-blocks 1024 --max-windows 64 --max-panes 64 --log-format text
udp	::	57715	77501	1	501	sharingd	/usr/libexec/sharingd
udp	0.0.0.0	59878	77598	1	501	homed	/System/Library/PrivateFrameworks/HomeKitDaemon.framework/Support/homed
udp	0.0.0.0	60300	74011	1	501	sheprd-remote-control	/Users/mac/Library/Caches/mbx/targets/v1/3f240a84334c34926de9366d3e5988b3117aadb35133fd2aa73de350920fecef/debug/Sheprd.app/Contents/MacOS/sheprd-remote-control serve --state-dir /Users/mac/.local/state/herdr/gpui/remote --port 7443 --bind all --privacy excerpt --device-idle-days 30 --relay https://sfo3.relay.sheprd.org --relay-pin CwavFJ088phCb422oqSczCoLrBYTe4rOm1L5pvaSmj4 --herdr-socket /Users/mac/.config/herdr/herdr-client.sock --chat-dir /Users/mac/.local/state/herdr/acp --core-socket /Users/mac/.local/
"#;

pub const GPU_PORTS: &str = r#"t=1797131828
complete=0
unreadable=364
source=procfs

tcp	0.0.0.0	22	-	-	0	-	-
tcp	::	22	-	-	0	-	-
tcp	127.0.0.53	53	-	-	974	-	-
tcp	127.0.0.54	53	-	-	974	-	-
tcp	172.17.0.1	53	-	-	974	-	-
tcp	127.0.0.1	631	-	-	0	-	-
tcp	::1	631	-	-	0	-	-
tcp	::	7443	4113604	4113583	1000	sheprd-remote-c	/usr/bin/sheprd-remote-control serve --state-dir /home/mac/.local/state/herdr/gpui/remote --port 7443 --bind all --privacy excerpt --device-idle-days 30 --herdr-socket /home/mac/.config/herdr/herdr-client.sock --chat-dir /home/mac/.local/state/herdr/acp --core-socket /run/user/1000/herdr-core/default.sock --core-session default
tcp	100.86.204.19	7777	1078135	4113583	1000	bedside	/home/mac/.local/bin/bedside daemon
tcp	127.0.0.1	8189	1499683	4113583	1000	python	/home/mac/.local/share/primed/current/.venv-server/bin/python -m primed --forwarded-port 8189 --allowed-origin http://lin-big-omarchy.tail0000.ts.net:8190 --allowed-origin http://lin-big-omarchy:8190 --allowed-origin http://lin-big-omarchy.local:8190 --allowed-origin http://100.86.204.19:8190 --allowed-origin http://[fd7a:115c:a1e0::5731:cc14]:8190 --allowed-origin http://192.168.1.219:8190 --allowed-origin https://lin-big-omarchy.tail0000.ts.net:8443
tcp	100.86.204.19	8190	-	-	0	-	-
tcp	127.0.0.1	8190	1499683	4113583	1000	python	/home/mac/.local/share/primed/current/.venv-server/bin/python -m primed --forwarded-port 8189 --allowed-origin http://lin-big-omarchy.tail0000.ts.net:8190 --allowed-origin http://lin-big-omarchy:8190 --allowed-origin http://lin-big-omarchy.local:8190 --allowed-origin http://100.86.204.19:8190 --allowed-origin http://[fd7a:115c:a1e0::5731:cc14]:8190 --allowed-origin http://192.168.1.219:8190 --allowed-origin https://lin-big-omarchy.tail0000.ts.net:8443
tcp	192.168.1.219	8190	1499687	4113583	1000	socat	/usr/bin/socat TCP-LISTEN:8190,bind=192.168.1.219,fork,reuseaddr TCP:127.0.0.1:8189
tcp	fd7a:115c:a1e0::5731:cc14	8190	-	-	0	-	-
tcp	100.86.204.19	8191	-	-	0	-	-
tcp	127.0.0.1	8191	4113608	4113583	1000	python3	/usr/bin/python3 /home/mac/src/primed-studio/.agent-state/reviews/server.py
tcp	fd7a:115c:a1e0::5731:cc14	8191	-	-	0	-	-
tcp	127.0.0.1	8316	2156750	2156708	1000	python	/home/mac/src/primed-worktrees/perf-stalls-13/.venv-server/bin/python /home/mac/src/primed-worktrees/perf-stalls-13/.scratch/perf/server.py .scratch/perf/home100k 100000 8316
tcp	100.86.204.19	8443	-	-	0	-	-
tcp	fd7a:115c:a1e0::5731:cc14	8443	-	-	0	-	-
tcp	100.86.204.19	8445	-	-	0	-	-
tcp	fd7a:115c:a1e0::5731:cc14	8445	-	-	0	-	-
tcp	127.0.0.1	33155	2167085	2166714	1000	python	/home/mac/src/primed-worktrees/acc-1212-p/.venv-server/bin/python /home/mac/src/primed-worktrees/acc-1212-p/services/fixtures/fixture-visibility.py --synthetic --port 33155
tcp	::1	33385	2167075	2166714	1000	node-MainThread	node /home/mac/src/primed-worktrees/acc-1212-p/tests/browser/chromium_server.js
tcp	::1	33529	2167065	2166714	1000	node-MainThread	node /home/mac/src/primed-worktrees/acc-1212-p/tests/browser/chromium_server.js
tcp	127.0.0.1	34505	2195279	2166714	1000	python	/home/mac/src/primed-worktrees/acc-1212-p/.venv-server/bin/python /home/mac/src/primed-worktrees/acc-1212-p/services/fixtures/fixture-visibility.py --synthetic --port 34505
tcp	127.0.0.1	37409	4117416	4113818	1000	claude	/home/mac/.local/share/mise/installs/claude/latest/claude --dangerously-skip-permissions
tcp	127.0.0.1	37491	2204054	2166714	1000	python	/home/mac/src/primed-worktrees/acc-1212-p/.venv-server/bin/python /home/mac/src/primed-worktrees/acc-1212-p/services/fixtures/fixture-gallery.py --count 60 --port 37491
tcp	::1	37625	2167103	2166714	1000	node-MainThread	node /home/mac/src/primed-worktrees/acc-1212-p/tests/browser/chromium_server.js
tcp	127.0.0.1	39415	2204235	2166714	1000	python	/home/mac/src/primed-worktrees/acc-1212-p/.venv-server/bin/python /home/mac/src/primed-worktrees/acc-1212-p/services/fixtures/fixture-visibility.py --synthetic --port 39415
tcp	fd7a:115c:a1e0::5731:cc14	39562	-	-	0	-	-
tcp	::1	42157	2167083	2166714	1000	node-MainThread	node /home/mac/src/primed-worktrees/acc-1212-p/tests/browser/chromium_server.js
tcp	::1	42235	2167055	2166714	1000	node-MainThread	node /home/mac/src/primed-worktrees/acc-1212-p/tests/browser/chromium_server.js
tcp	127.0.0.1	43277	4117951	4113817	1000	claude	/home/mac/.local/share/mise/installs/claude/latest/claude --dangerously-skip-permissions
tcp	::1	44903	2167115	2166714	1000	node-MainThread	node /home/mac/src/primed-worktrees/acc-1212-p/tests/browser/chromium_server.js
tcp	127.0.0.1	46587	-	-	0	-	-
tcp	127.0.0.1	49309	2203765	2166714	1000	python	/home/mac/src/primed-worktrees/acc-1212-p/.venv-server/bin/python /home/mac/src/primed-worktrees/acc-1212-p/services/fixtures/fixture-visibility.py --synthetic --port 49309
tcp	::1	49777	1820866	1	1000	bedside	/home/mac/scratch/bedside-pr180/target/release/bedside daemon --config /home/mac/scratch/bedside-bench/config.toml --data /home/mac/scratch/bedside-bench/data --socket /home/mac/scratch/bedside-bench/sock
tcp	127.0.0.1	53687	2205120	2166714	1000	python	/home/mac/src/primed-worktrees/acc-1212-p/.venv-server/bin/python /home/mac/src/primed-worktrees/acc-1212-p/services/fixtures/fixture-visibility.py --synthetic --port 53687
tcp	100.86.204.19	53900	-	-	0	-	-
tcp	127.0.0.1	55615	2196008	2166714	1000	python	/home/mac/src/primed-worktrees/acc-1212-p/.venv-server/bin/python /home/mac/src/primed-worktrees/acc-1212-p/services/fixtures/fixture-visibility.py --synthetic --port 55615
tcp	127.0.0.1	57285	2200314	2166714	1000	python	/home/mac/src/primed-worktrees/acc-1212-p/.venv-server/bin/python /home/mac/src/primed-worktrees/acc-1212-p/services/fixtures/fixture-gallery.py --count 60 --port 57285
tcp	127.0.0.1	57353	2207154	2166714	1000	python	/home/mac/src/primed-worktrees/acc-1212-p/.venv-server/bin/python /home/mac/src/primed-worktrees/acc-1212-p/services/fixtures/fixture-layout.py --synthetic --port 57353
tcp	127.0.0.1	59807	2191905	2166714	1000	python	/home/mac/src/primed-worktrees/acc-1212-p/.venv-server/bin/python /home/mac/src/primed-worktrees/acc-1212-p/services/fixtures/fixture-guides.py --directory /home/mac/src/primed-worktrees/acc-1212-p/results/browser-all/20261212-191024-1587927-bcfb/worker-2/guide_forms/fixture-dir --port 59807
tcp	127.0.0.1	60247	1817489	1	1000	bedside	/home/mac/scratch/bedside-pr180/target/release/bedside daemon --config /home/mac/scratch/bedside-bench/config.toml --data /home/mac/scratch/bedside-bench/data --socket /home/mac/scratch/bedside-bench/sock
tcp	127.0.0.1	60361	2195861	2166714	1000	python	/home/mac/src/primed-worktrees/acc-1212-p/.venv-server/bin/python /home/mac/src/primed-worktrees/acc-1212-p/services/fixtures/fixture-gallery.py --count 60 --port 60361
udp	127.0.0.53	53	-	-	974	-	-
udp	127.0.0.54	53	-	-	974	-	-
udp	172.17.0.1	53	-	-	974	-	-
udp	0.0.0.0	5353	-	-	967	-	-
udp	0.0.0.0	5353	4113604	4113583	1000	sheprd-remote-c	/usr/bin/sheprd-remote-control serve --state-dir /home/mac/.local/state/herdr/gpui/remote --port 7443 --bind all --privacy excerpt --device-idle-days 30 --herdr-socket /home/mac/.config/herdr/herdr-client.sock --chat-dir /home/mac/.local/state/herdr/acp --core-socket /run/user/1000/herdr-core/default.sock --core-session default
udp	::	5353	-	-	967	-	-
udp	::	5353	4113604	4113583	1000	sheprd-remote-c	/usr/bin/sheprd-remote-control serve --state-dir /home/mac/.local/state/herdr/gpui/remote --port 7443 --bind all --privacy excerpt --device-idle-days 30 --herdr-socket /home/mac/.config/herdr/herdr-client.sock --chat-dir /home/mac/.local/state/herdr/acp --core-socket /run/user/1000/herdr-core/default.sock --core-session default
udp	0.0.0.0	40859	4113614	4113583	1000	rex	/home/mac/.local/bin/rex server run --log-format text --tailscale --tailscale-hostname lin-big-omarchy-rex
udp	0.0.0.0	40859	4113614	4113583	1000	rex	/home/mac/.local/bin/rex server run --log-format text --tailscale --tailscale-hostname lin-big-omarchy-rex
udp	0.0.0.0	40859	4113614	4113583	1000	rex	/home/mac/.local/bin/rex server run --log-format text --tailscale --tailscale-hostname lin-big-omarchy-rex
udp	0.0.0.0	40859	4113614	4113583	1000	rex	/home/mac/.local/bin/rex server run --log-format text --tailscale --tailscale-hostname lin-big-omarchy-rex
udp	0.0.0.0	40859	4113614	4113583	1000	rex	/home/mac/.local/bin/rex server run --log-format text --tailscale --tailscale-hostname lin-big-omarchy-rex
udp	0.0.0.0	40859	4113614	4113583	1000	rex	/home/mac/.local/bin/rex server run --log-format text --tailscale --tailscale-hostname lin-big-omarchy-rex
udp	0.0.0.0	40859	4113614	4113583	1000	rex	/home/mac/.local/bin/rex server run --log-format text --tailscale --tailscale-hostname lin-big-omarchy-rex
udp	0.0.0.0	40859	4113614	4113583	1000	rex	/home/mac/.local/bin/rex server run --log-format text --tailscale --tailscale-hostname lin-big-omarchy-rex
udp	0.0.0.0	40859	4113614	4113583	1000	rex	/home/mac/.local/bin/rex server run --log-format text --tailscale --tailscale-hostname lin-big-omarchy-rex
udp	0.0.0.0	40859	4113614	4113583	1000	rex	/home/mac/.local/bin/rex server run --log-format text --tailscale --tailscale-hostname lin-big-omarchy-rex
udp	0.0.0.0	40859	4113614	4113583	1000	rex	/home/mac/.local/bin/rex server run --log-format text --tailscale --tailscale-hostname lin-big-omarchy-rex
udp	0.0.0.0	40859	4113614	4113583	1000	rex	/home/mac/.local/bin/rex server run --log-format text --tailscale --tailscale-hostname lin-big-omarchy-rex
udp	0.0.0.0	41641	-	-	0	-	-
udp	::	41641	-	-	0	-	-
udp	0.0.0.0	49145	4113604	4113583	1000	sheprd-remote-c	/usr/bin/sheprd-remote-control serve --state-dir /home/mac/.local/state/herdr/gpui/remote --port 7443 --bind all --privacy excerpt --device-idle-days 30 --herdr-socket /home/mac/.config/herdr/herdr-client.sock --chat-dir /home/mac/.local/state/herdr/acp --core-socket /run/user/1000/herdr-core/default.sock --core-session default
udp	::	52968	4113614	4113583	1000	rex	/home/mac/.local/bin/rex server run --log-format text --tailscale --tailscale-hostname lin-big-omarchy-rex
udp	::	52968	4113614	4113583	1000	rex	/home/mac/.local/bin/rex server run --log-format text --tailscale --tailscale-hostname lin-big-omarchy-rex
udp	::	52968	4113614	4113583	1000	rex	/home/mac/.local/bin/rex server run --log-format text --tailscale --tailscale-hostname lin-big-omarchy-rex
udp	::	52968	4113614	4113583	1000	rex	/home/mac/.local/bin/rex server run --log-format text --tailscale --tailscale-hostname lin-big-omarchy-rex
udp	::	52968	4113614	4113583	1000	rex	/home/mac/.local/bin/rex server run --log-format text --tailscale --tailscale-hostname lin-big-omarchy-rex
udp	::	52968	4113614	4113583	1000	rex	/home/mac/.local/bin/rex server run --log-format text --tailscale --tailscale-hostname lin-big-omarchy-rex
udp	::	52968	4113614	4113583	1000	rex	/home/mac/.local/bin/rex server run --log-format text --tailscale --tailscale-hostname lin-big-omarchy-rex
udp	::	52968	4113614	4113583	1000	rex	/home/mac/.local/bin/rex server run --log-format text --tailscale --tailscale-hostname lin-big-omarchy-rex
udp	::	52968	4113614	4113583	1000	rex	/home/mac/.local/bin/rex server run --log-format text --tailscale --tailscale-hostname lin-big-omarchy-rex
udp	::	52968	4113614	4113583	1000	rex	/home/mac/.local/bin/rex server run --log-format text --tailscale --tailscale-hostname lin-big-omarchy-rex
udp	::	52968	4113614	4113583	1000	rex	/home/mac/.local/bin/rex server run --log-format text --tailscale --tailscale-hostname lin-big-omarchy-rex
udp	::	52968	4113614	4113583	1000	rex	/home/mac/.local/bin/rex server run --log-format text --tailscale --tailscale-hostname lin-big-omarchy-rex
"#;
