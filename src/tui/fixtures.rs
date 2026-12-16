//! Made-up answers for the TUI's tests, in the shape real daemons send:
//! `t` (listening sockets) from a Mac (macOS, the root helper) and a Linux
//! machine (the daemon not root). The addresses are from the ranges kept
//! for documentation.

pub const MAC_PORTS: &str = r#"t=1797131828
complete=1
unreadable=0
source=helper

tcp	0.0.0.0	22	1	0	0	launchd	/sbin/launchd
tcp	::	22	1	0	0	launchd	/sbin/launchd
tcp	0.0.0.0	80	77485	1	501	Python	/opt/homebrew/bin/Python /Users/sam/src/catalog-hub/hub.py --catalog /Users/sam/src/catalog-hub/catalog.json serve
tcp	::	80	77485	1	501	Python	/opt/homebrew/bin/Python /Users/sam/src/catalog-hub/hub.py --catalog /Users/sam/src/catalog-hub/catalog.json serve
tcp	0.0.0.0	88	413	1	0	kdc	/System/Library/PrivateFrameworks/Heimdal.framework/Helpers/kdc
tcp	::	88	413	1	0	kdc	/System/Library/PrivateFrameworks/Heimdal.framework/Helpers/kdc
tcp	0.0.0.0	445	1	0	0	launchd	/sbin/launchd
tcp	::	445	1	0	0	launchd	/sbin/launchd
tcp	203.0.113.4	2708	84874	1	0	com.example.vpn.network-extension	/Library/SystemExtensions/com.example.vpn.network-extension.systemextension/Contents/MacOS/com.example.vpn.network-extension
tcp	2001:db8::cf39:5068	2708	84874	1	0	com.example.vpn.network-extension	/Library/SystemExtensions/com.example.vpn.network-extension.systemextension/Contents/MacOS/com.example.vpn.network-extension
tcp	0.0.0.0	5000	77489	1	501	ControlCenter	/System/Library/CoreServices/ControlCenter.app/Contents/MacOS/ControlCenter
tcp	::	5000	77489	1	501	ControlCenter	/System/Library/CoreServices/ControlCenter.app/Contents/MacOS/ControlCenter
tcp	0.0.0.0	7000	77489	1	501	ControlCenter	/System/Library/CoreServices/ControlCenter.app/Contents/MacOS/ControlCenter
tcp	::	7000	77489	1	501	ControlCenter	/System/Library/CoreServices/ControlCenter.app/Contents/MacOS/ControlCenter
tcp	127.0.0.1	5173	6300	6290	501	node	node /Users/sam/src/shop-frontend/node_modules/.bin/vite --port 5173
tcp	::1	5173	6300	6290	501	node	node /Users/sam/src/shop-frontend/node_modules/.bin/vite --port 5173
tcp	127.0.0.1	5432	6120	1	501	postgres	/opt/homebrew/opt/postgresql/bin/postgres -D /Users/sam/data/shop
tcp	::1	5432	6120	1	501	postgres	/opt/homebrew/opt/postgresql/bin/postgres -D /Users/sam/data/shop
tcp	192.0.2.19	7777	5120	1	501	bedside	/opt/homebrew/bin/bedside daemon
tcp	203.0.113.4	7777	5120	1	501	bedside	/opt/homebrew/bin/bedside daemon
tcp	127.0.0.1	8021	1	0	0	launchd	/sbin/launchd
tcp	::1	8021	1	0	0	launchd	/sbin/launchd
tcp	203.0.113.4	8765	84874	1	0	com.example.vpn.network-extension	/Library/SystemExtensions/com.example.vpn.network-extension.systemextension/Contents/MacOS/com.example.vpn.network-extension
tcp	127.0.0.1	49200	6401	6400	501	Example Editor Helper (Plugin)	/Users/sam/Applications/Example Editor.app/Contents/MacOS/Example Editor Helper (Plugin) --node-ipc
tcp	127.0.0.1	49211	6402	6400	501	Example Editor Helper (Plugin)	/Users/sam/Applications/Example Editor.app/Contents/MacOS/Example Editor Helper (Plugin) --node-ipc
tcp	127.0.0.1	49222	6403	6400	501	Example Editor Helper (Plugin)	/Users/sam/Applications/Example Editor.app/Contents/MacOS/Example Editor Helper (Plugin) --node-ipc
tcp	127.0.0.1	49233	6404	6400	501	Example Editor Helper (Plugin)	/Users/sam/Applications/Example Editor.app/Contents/MacOS/Example Editor Helper (Plugin) --node-ipc
tcp	127.0.0.1	49244	6405	6400	501	Example Editor Helper (Plugin)	/Users/sam/Applications/Example Editor.app/Contents/MacOS/Example Editor Helper (Plugin) --node-ipc
tcp	127.0.0.1	49255	6406	6400	501	Example Editor Helper (Plugin)	/Users/sam/Applications/Example Editor.app/Contents/MacOS/Example Editor Helper (Plugin) --node-ipc
tcp	127.0.0.1	49266	6407	6400	501	Example Editor Helper (Plugin)	/Users/sam/Applications/Example Editor.app/Contents/MacOS/Example Editor Helper (Plugin) --node-ipc
tcp	127.0.0.1	49277	6408	6400	501	Example Editor Helper (Plugin)	/Users/sam/Applications/Example Editor.app/Contents/MacOS/Example Editor Helper (Plugin) --node-ipc
tcp	0.0.0.0	49500	77530	1	501	rapportd	/usr/libexec/rapportd
tcp	::	49500	77530	1	501	rapportd	/usr/libexec/rapportd
tcp	127.0.0.1	52100	6500	1	501	notes-sync	/Users/sam/.local/bin/notes-sync --vault /Users/sam/Documents/notes
tcp	::1	52100	6500	1	501	notes-sync	/Users/sam/.local/bin/notes-sync --vault /Users/sam/Documents/notes
tcp	127.0.0.1	57588	84874	1	0	com.example.vpn.network-extension	/Library/SystemExtensions/com.example.vpn.network-extension.systemextension/Contents/MacOS/com.example.vpn.network-extension
tcp	127.0.0.1	60300	74011	1	501	demo-remote-control	/Users/sam/Applications/Demo.app/Contents/MacOS/demo-remote-control --port 60300
udp	0.0.0.0	88	413	1	0	kdc	/System/Library/PrivateFrameworks/Heimdal.framework/Helpers/kdc
udp	::	88	413	1	0	kdc	/System/Library/PrivateFrameworks/Heimdal.framework/Helpers/kdc
udp	0.0.0.0	137	1	0	0	launchd	/sbin/launchd
udp	0.0.0.0	137	9200	1	222	netbiosd	/usr/sbin/netbiosd
udp	0.0.0.0	138	1	0	0	launchd	/sbin/launchd
udp	0.0.0.0	138	9200	1	222	netbiosd	/usr/sbin/netbiosd
udp	0.0.0.0	3722	77530	1	501	rapportd	/usr/libexec/rapportd
udp	::	3722	77530	1	501	rapportd	/usr/libexec/rapportd
udp	0.0.0.0	5353	478	1	65	mDNSResponder	/usr/sbin/mDNSResponder
udp	::	5353	478	1	65	mDNSResponder	/usr/sbin/mDNSResponder
udp	0.0.0.0	5353	61161	61154	501	Example Browser Helper	/Applications/Example Browser.app/Contents/Frameworks/Example Browser Helper.app/Contents/MacOS/Example Browser Helper --type=utility --lang=en
udp	::	5353	61161	61154	501	Example Browser Helper	/Applications/Example Browser.app/Contents/Frameworks/Example Browser Helper.app/Contents/MacOS/Example Browser Helper --type=utility --lang=en
udp	0.0.0.0	41641	84874	1	0	com.example.vpn.network-extension	/Library/SystemExtensions/com.example.vpn.network-extension.systemextension/Contents/MacOS/com.example.vpn.network-extension
udp	::	41641	84874	1	0	com.example.vpn.network-extension	/Library/SystemExtensions/com.example.vpn.network-extension.systemextension/Contents/MacOS/com.example.vpn.network-extension
udp	0.0.0.0	60300	74011	1	501	demo-remote-control	/Users/sam/Applications/Demo.app/Contents/MacOS/demo-remote-control --port 60300
udp	0.0.0.0	50000	77501	1	501	sharingd	/usr/libexec/sharingd
udp	::	50137	77501	1	501	sharingd	/usr/libexec/sharingd
udp	0.0.0.0	50274	77501	1	501	sharingd	/usr/libexec/sharingd
udp	::	50411	77501	1	501	sharingd	/usr/libexec/sharingd
udp	0.0.0.0	50548	77501	1	501	sharingd	/usr/libexec/sharingd
udp	::	50685	77501	1	501	sharingd	/usr/libexec/sharingd
udp	0.0.0.0	50822	77501	1	501	sharingd	/usr/libexec/sharingd
udp	::	50959	77501	1	501	sharingd	/usr/libexec/sharingd
udp	0.0.0.0	51096	77501	1	501	sharingd	/usr/libexec/sharingd
udp	::	51233	77501	1	501	sharingd	/usr/libexec/sharingd
udp	0.0.0.0	51370	77501	1	501	sharingd	/usr/libexec/sharingd
udp	::	51507	77501	1	501	sharingd	/usr/libexec/sharingd
udp	0.0.0.0	51644	77501	1	501	sharingd	/usr/libexec/sharingd
udp	::	51781	77501	1	501	sharingd	/usr/libexec/sharingd
udp	0.0.0.0	51918	77501	1	501	sharingd	/usr/libexec/sharingd
udp	::	52055	77501	1	501	sharingd	/usr/libexec/sharingd
udp	0.0.0.0	52192	77501	1	501	sharingd	/usr/libexec/sharingd
udp	::	52329	77501	1	501	sharingd	/usr/libexec/sharingd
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
tcp	::	7443	4113604	4113583	1000	demo-remote-con	/usr/bin/demo-remote-control serve --state-dir /home/sam/.local/state/demo --port 7443 --bind all
tcp	203.0.113.7	7777	1078135	4113583	1000	bedside	/home/sam/.local/bin/bedside daemon
tcp	127.0.0.1	8189	1499683	4113583	1000	python	/home/sam/src/photo-studio/.venv/bin/python -m photo_studio --port 8189
tcp	127.0.0.1	8190	1499683	4113583	1000	python	/home/sam/src/photo-studio/.venv/bin/python -m photo_studio --port 8189
tcp	192.0.2.21	8190	1499687	4113583	1000	socat	/usr/bin/socat TCP-LISTEN:8190,bind=192.0.2.21,fork,reuseaddr TCP:127.0.0.1:8189
tcp	203.0.113.7	8190	-	-	0	-	-
tcp	2001:db8::5731:cc14	8190	-	-	0	-	-
tcp	203.0.113.7	8191	-	-	0	-	-
tcp	2001:db8::5731:cc14	8191	-	-	0	-	-
tcp	203.0.113.7	8443	-	-	0	-	-
tcp	2001:db8::5731:cc14	8443	-	-	0	-	-
tcp	203.0.113.7	8445	-	-	0	-	-
tcp	2001:db8::5731:cc14	8445	-	-	0	-	-
tcp	127.0.0.1	33100	2167085	2166714	1000	python	/home/sam/src/photo-studio/.venv/bin/python /home/sam/src/photo-studio/tests/fixture_0.py
tcp	127.0.0.1	34911	2167182	2166714	1000	python	/home/sam/src/photo-studio/.venv/bin/python /home/sam/src/photo-studio/tests/fixture_1.py
tcp	127.0.0.1	36722	2167279	2166714	1000	python	/home/sam/src/photo-studio/.venv/bin/python /home/sam/src/photo-studio/tests/fixture_2.py
tcp	127.0.0.1	38533	2167376	2166714	1000	python	/home/sam/src/photo-studio/.venv/bin/python /home/sam/src/photo-studio/tests/fixture_3.py
tcp	127.0.0.1	40344	2167473	2166714	1000	python	/home/sam/src/photo-studio/.venv/bin/python /home/sam/src/photo-studio/tests/fixture_4.py
tcp	127.0.0.1	42155	2167570	2166714	1000	python	/home/sam/src/photo-studio/.venv/bin/python /home/sam/src/photo-studio/tests/fixture_5.py
tcp	127.0.0.1	43966	2167667	2166714	1000	python	/home/sam/src/photo-studio/.venv/bin/python /home/sam/src/photo-studio/tests/fixture_6.py
tcp	127.0.0.1	45777	2167764	2166714	1000	python	/home/sam/src/photo-studio/.venv/bin/python /home/sam/src/photo-studio/tests/fixture_7.py
tcp	127.0.0.1	47588	2167861	2166714	1000	python	/home/sam/src/photo-studio/.venv/bin/python /home/sam/src/photo-studio/tests/fixture_8.py
tcp	127.0.0.1	49399	2167958	2166714	1000	python	/home/sam/src/photo-studio/.venv/bin/python /home/sam/src/photo-studio/tests/fixture_9.py
tcp	127.0.0.1	51210	2168055	2166714	1000	python	/home/sam/src/photo-studio/.venv/bin/python /home/sam/src/photo-studio/tests/fixture_10.py
tcp	127.0.0.1	53021	2168152	2166714	1000	python	/home/sam/src/photo-studio/.venv/bin/python /home/sam/src/photo-studio/tests/fixture_11.py
tcp	127.0.0.1	54832	2168249	2166714	1000	python	/home/sam/src/photo-studio/.venv/bin/python /home/sam/src/photo-studio/tests/fixture_12.py
tcp	::1	33385	2167055	2166714	1000	node-MainThread	node /home/sam/src/photo-studio/tests/browser_server.js
tcp	::1	35092	2167065	2166714	1000	node-MainThread	node /home/sam/src/photo-studio/tests/browser_server.js
tcp	::1	36799	2167075	2166714	1000	node-MainThread	node /home/sam/src/photo-studio/tests/browser_server.js
tcp	::1	38506	2167085	2166714	1000	node-MainThread	node /home/sam/src/photo-studio/tests/browser_server.js
tcp	::1	40213	2167095	2166714	1000	node-MainThread	node /home/sam/src/photo-studio/tests/browser_server.js
tcp	::1	41920	2167105	2166714	1000	node-MainThread	node /home/sam/src/photo-studio/tests/browser_server.js
tcp	::1	43627	2167115	2166714	1000	node-MainThread	node /home/sam/src/photo-studio/tests/browser_server.js
tcp	::1	49777	1820866	1	1000	bedside	/home/sam/scratch/bedside daemon --config /home/sam/scratch/config.toml --data /home/sam/scratch/data
tcp	127.0.0.1	46587	-	-	0	-	-
tcp	2001:db8::5731:cc14	39562	-	-	0	-	-
tcp	203.0.113.7	53900	-	-	0	-	-
udp	127.0.0.53	53	-	-	974	-	-
udp	127.0.0.54	53	-	-	974	-	-
udp	172.17.0.1	53	-	-	974	-	-
udp	0.0.0.0	5353	-	-	967	-	-
udp	0.0.0.0	5353	4113604	4113583	1000	demo-remote-con	/usr/bin/demo-remote-control serve --state-dir /home/sam/.local/state/demo --port 7443 --bind all
udp	::	5353	-	-	967	-	-
udp	::	5353	4113604	4113583	1000	demo-remote-con	/usr/bin/demo-remote-control serve --state-dir /home/sam/.local/state/demo --port 7443 --bind all
udp	0.0.0.0	40663	-	-	0	-	-
udp	0.0.0.0	40676	-	-	0	-	-
udp	0.0.0.0	40689	-	-	0	-	-
udp	0.0.0.0	40702	-	-	0	-	-
udp	0.0.0.0	40715	-	-	0	-	-
udp	0.0.0.0	40859	4113614	4113583	1000	termshare	/home/sam/.local/bin/termshare server run --log-format text
udp	0.0.0.0	40859	4113614	4113583	1000	termshare	/home/sam/.local/bin/termshare server run --log-format text
udp	0.0.0.0	40859	4113614	4113583	1000	termshare	/home/sam/.local/bin/termshare server run --log-format text
udp	0.0.0.0	40859	4113614	4113583	1000	termshare	/home/sam/.local/bin/termshare server run --log-format text
udp	0.0.0.0	40859	4113614	4113583	1000	termshare	/home/sam/.local/bin/termshare server run --log-format text
udp	0.0.0.0	40859	4113614	4113583	1000	termshare	/home/sam/.local/bin/termshare server run --log-format text
udp	0.0.0.0	40859	4113614	4113583	1000	termshare	/home/sam/.local/bin/termshare server run --log-format text
udp	0.0.0.0	40859	4113614	4113583	1000	termshare	/home/sam/.local/bin/termshare server run --log-format text
udp	0.0.0.0	40859	4113614	4113583	1000	termshare	/home/sam/.local/bin/termshare server run --log-format text
udp	0.0.0.0	40859	4113614	4113583	1000	termshare	/home/sam/.local/bin/termshare server run --log-format text
udp	0.0.0.0	40859	4113614	4113583	1000	termshare	/home/sam/.local/bin/termshare server run --log-format text
udp	0.0.0.0	40859	4113614	4113583	1000	termshare	/home/sam/.local/bin/termshare server run --log-format text
udp	0.0.0.0	40859	4113614	4113583	1000	termshare	/home/sam/.local/bin/termshare server run --log-format text
udp	0.0.0.0	40859	4113614	4113583	1000	termshare	/home/sam/.local/bin/termshare server run --log-format text
udp	0.0.0.0	40859	4113614	4113583	1000	termshare	/home/sam/.local/bin/termshare server run --log-format text
udp	0.0.0.0	40859	4113614	4113583	1000	termshare	/home/sam/.local/bin/termshare server run --log-format text
udp	0.0.0.0	40859	4113614	4113583	1000	termshare	/home/sam/.local/bin/termshare server run --log-format text
udp	0.0.0.0	40859	4113614	4113583	1000	termshare	/home/sam/.local/bin/termshare server run --log-format text
udp	0.0.0.0	40859	4113614	4113583	1000	termshare	/home/sam/.local/bin/termshare server run --log-format text
udp	0.0.0.0	40859	4113614	4113583	1000	termshare	/home/sam/.local/bin/termshare server run --log-format text
udp	0.0.0.0	40859	4113614	4113583	1000	termshare	/home/sam/.local/bin/termshare server run --log-format text
udp	0.0.0.0	40859	4113614	4113583	1000	termshare	/home/sam/.local/bin/termshare server run --log-format text
udp	0.0.0.0	40859	4113614	4113583	1000	termshare	/home/sam/.local/bin/termshare server run --log-format text
udp	0.0.0.0	40859	4113614	4113583	1000	termshare	/home/sam/.local/bin/termshare server run --log-format text
"#;
