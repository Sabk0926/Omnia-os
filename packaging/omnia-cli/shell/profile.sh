# Omnia: after a failed command in an interactive bash, offer `why` to explain
# it. The hook itself checks that the shell is interactive, and loads once.
if [ -n "${BASH_VERSION-}" ] && [ -r /usr/share/omnia/shell/omnia.bash ]; then
	. /usr/share/omnia/shell/omnia.bash
fi
