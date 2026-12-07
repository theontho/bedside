#!/bin/sh
# Install vitals-py for the current user: the package goes to
# $PREFIX/share/vitals-py (byte-compiled), the launcher to $PREFIX/bin/vitals-py.
#
#   ./install.sh [PREFIX]          (default ~/.local)
#   PYTHON=/usr/bin/python3.14 ./install.sh
#
# Standard library only; Python 3.12 or newer.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
prefix=${1:-$HOME/.local}
py=${PYTHON:-$(command -v python3)}
"$py" -c 'import sys; sys.exit(0 if sys.version_info >= (3, 12) else 1)' || {
    echo "vitals-py needs Python 3.12 or newer ($py is older)" >&2
    exit 1
}
py=$("$py" -c 'import sys; print(sys.executable)')
lib=$prefix/share/vitals-py
mkdir -p "$lib" "$prefix/bin"
# replace the package atomically: build beside it, then swap the directory
stage=$(mktemp -d "$lib/.stage.XXXXXX")
cp -R "$here/vitals_py" "$stage/vitals_py"
find "$stage/vitals_py" -name __pycache__ -type d -prune -exec rm -rf {} +
"$py" -m compileall -q -j 0 "$stage/vitals_py"
if [ -d "$lib/vitals_py" ]; then
    mv "$lib/vitals_py" "$stage/old"
fi
mv "$stage/vitals_py" "$lib/vitals_py"
rm -rf "${stage:?}"
# -P: do not put the working directory on sys.path; -I is not used so that
# PYTHONPATH-free installs still find the package through the explicit path
cat > "$prefix/bin/vitals-py.new" <<EOF
#!/bin/sh
PYTHONPATH="$lib" exec "$py" -P -m vitals_py "\$@"
EOF
chmod 0755 "$prefix/bin/vitals-py.new"
mv -f "$prefix/bin/vitals-py.new" "$prefix/bin/vitals-py"
echo "installed $prefix/bin/vitals-py ($py, package in $lib)"
