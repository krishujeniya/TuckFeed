# TuckFeed

**Stream Android gameplay and desktop windows live to Kick and YouTube—with an automatic privacy curtain that hides terminals before anything sensitive appears on screen.**

TuckFeed is a lightweight Linux streaming tool built for creators who want smooth `1080p60` broadcasts without heavy studio software. Go live to **Kick**, **YouTube**, or **both at the same time** with one command.

---

## One-Line Install

```bash
curl -fsSL https://raw.githubusercontent.com/krishujeniya/TuckFeed/main/scripts/install.sh | bash
```

---

## Quick Start

1. **Connect your Kick and/or YouTube stream key:**
   ```bash
   tuckfeed --init
   ```
2. **Verify your device and connection:**
   ```bash
   tuckfeed --check
   ```
3. **Go live:**
   ```bash
   tuckfeed
   ```

---

## Why Streamers Use TuckFeed

- **Stream to Kick, YouTube, or Both:** Broadcast to a single platform or multistream to Kick and YouTube simultaneously from one feed.
- **Automatic Terminal Privacy Curtain:** Whenever a terminal opens, gains focus, or covers your active window, TuckFeed instantly switches viewers to a clean **COMING SOON** screen so passwords, keys, and commands never leak on stream.
- **Zero-Drop Scene Switching (`1`–`9`):** Switch smoothly between **Coming Soon**, **Mobile Screen**, and open **Desktop Windows** without disconnecting your broadcast.
- **Built for Any Linux Hardware:** Runs smoothly on low-RAM laptops and automatically selects the best encoder for your system (AMD, NVIDIA, Intel, or CPU).
- **Clean On-Screen Branding:** Frames your mobile gameplay flush at the top with a customizable bottom bar for your channel title, logo, and social handles.
- **Auto Intro & Outro:** Plays a **STARTING STREAM** intro when you go live and a **THANKS FOR WATCHING** outro when you end the stream.

---

## Live Keyboard Controls

| Key | Action |
| --- | --- |
| `1` | Switch to **Coming Soon** privacy screen |
| `2` | Switch to **Mobile Screen** |
| `3`–`9` | Switch to an open **Desktop Window** |
| `r` | Refresh the open window list |
| `q` | Play **Outro** and end stream cleanly (press `q` twice to skip outro) |
| `Ctrl+C` | Stop immediately |

---

## Popular Stream Options

```bash
tuckfeed --mic                  # Include your microphone
tuckfeed --cam                  # Add webcam picture-in-picture
tuckfeed --fit zoom             # Fill 16:9 screen without bottom bar
tuckfeed --title "MY CHANNEL"   # Set your bottom-bar display name
tuckfeed --social "x:@handle"   # Show your social handle on screen
```

Need help with Kick/YouTube keys, custom logos, or audio/camera setup? See the [Setup & Usage Guide](docs/setup.md).
