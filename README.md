# Apple Music TUI

A keyboard-driven Apple Music client for Linux. Search the catalog, browse your library, and manage your queue from the terminal.

<img width="400" alt="Apple Music TUI search screen" src="https://github.com/user-attachments/assets/7649631d-5420-491c-8d6a-575869afd1f5" />

## Install

Download the Linux tarball for your architecture from [GitHub Releases](https://github.com/mikusgabriel/apple-music-tui/releases). The release includes the playback engine and its Widevine-enabled runtime.

Run the installer with the path to your downloaded tarball:

```bash
curl -fsSL https://raw.githubusercontent.com/mikusgabriel/apple-music-tui/main/scripts/install.sh -o install-amt.sh
bash install-amt.sh /path/to/apple-music-tui-linux.tar.gz
~/.local/bin/amt
```

Sign in to Apple Music when prompted. Full-length playback requires an Apple Music subscription. Press `?` in the app to see the controls.
