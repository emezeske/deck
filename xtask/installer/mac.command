#!/bin/bash
here="$(cd "$(dirname "$0")" && pwd)/Deck"
case "$(uname -m)" in
    arm64) target=aarch64-apple-darwin ;;
    *) target=x86_64-apple-darwin ;;
esac
echo "Your Mac password lets Deck keep this Mac awake while plugged in."
if ! sudo pmset -c sleep 0; then
    echo "The sleep setting was not changed. Installing Deck anyway."
fi
"$here/packages/$target/Deck.app/Contents/MacOS/deck" setup "$here"
echo
echo "You can close this window."
