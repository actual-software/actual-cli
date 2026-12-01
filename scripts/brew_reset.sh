# Reset Linuxbrew to actual 0.16.0 from the tap's v0.16.0 commit, with the branch build in the keg.
# Usage: brew_reset.sh <origin-url> <binary for the 0.16.0 keg>
set -e
export PATH=/home/linuxbrew/.linuxbrew/bin:$PATH HOMEBREW_NO_ENV_HINTS=1 HOMEBREW_NO_AUTO_UPDATE=1
T=$(brew --repo actual-software/actual)
git -C $T remote set-url origin https://github.com/actual-software/homebrew-actual
git -C $T fetch -q origin; git -C $T reset -q --hard 01d176a
brew uninstall -q --force actual-software/actual/actual >/dev/null 2>&1 || true
brew install -q actual-software/actual/actual >/dev/null 2>&1
git -C $T remote set-url origin "$1"
C=/home/linuxbrew/.linuxbrew/Cellar/actual/0.16.0/bin/actual
chmod u+w $C; cp "$2" $C
echo "reset: keg $(ls /home/linuxbrew/.linuxbrew/Cellar/actual), tap $(git -C $T log --oneline -1), origin $1"
