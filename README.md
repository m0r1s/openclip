<h1 align="center">
  <img src="docs/readme/logo.webp" width="84" alt=""><br>
  OpenClip
</h1>

<p align="center">
  A small replay clipper for Windows. It records in the background,<br>
  and when you press <kbd>F8</kbd> it saves the last 30 seconds as a video.
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-e8e8e8?labelColor=1c1c1e" alt="License: MIT"></a>
  <img src="https://img.shields.io/badge/Windows-10%20%7C%2011-e8e8e8?labelColor=1c1c1e" alt="Windows 10 and 11">
  <img src="https://img.shields.io/badge/made%20with-Rust-e8e8e8?labelColor=1c1c1e" alt="Made with Rust">
  <img src="https://img.shields.io/badge/status-early-e8e8e8?labelColor=1c1c1e" alt="Status: early">
</p>

<p align="center">
  <a href="https://github.com/m0r1s/openclip/releases/latest/download/openclip.exe"><b>Download for Windows</b></a> · <a href="https://moris.fun/openclip">Website</a> · <a href="https://github.com/m0r1s/openclip/releases">All versions</a> · <a href="https://discord.com/invite/2fraBuhe3m">Discord</a>
</p>

<p align="center">
  <picture>
    <source srcset="docs/readme/demo.avif" type="image/avif">
    <img src="docs/readme/demo.webp" width="960" alt="A PEAK clip is opened, cut down to the best four seconds and saved as a new clip">
  </picture>
</p>

The whole program is one file of 1.5 MB. There is no installer and no account, and no clip gets uploaded. The last few seconds of your screen sit in memory until you press the key, and none of it is written to the disk before that, unless you choose the disk in the settings.

## Getting started

> [!NOTE]
> OpenClip is early. I have only tested it on one PC with an NVIDIA card. If you have AMD or Intel, I'd love to hear how it goes.

1. Download [openclip.exe](https://github.com/m0r1s/openclip/releases/latest/download/openclip.exe) and put it in a folder you can write to. It keeps its settings file next to itself.
2. Start it. If Windows warns you, [this is why](#questions). An icon shows up next to the clock.
3. Press <kbd>F8</kbd>. The clip lands in `OpenClip` in your Videos folder.

You need 64-bit Windows 10 or 11 and a graphics card that can encode H.264.

## What it does

### Library

All your clips on one page, with search, favorites, sorting and a filter per game. MP4, MKV and MOV clips from other programs open too: choose their folder in the settings, and nothing gets moved. If you delete the wrong one, you can undo it.

<img src="docs/readme/library.webp" alt="The library with clips from PEAK, Minecraft, Backrooms Escape Together, Rocket League, Counter-Strike and Rainbow Six Siege">

### Editor

Drag the two ends to the part you want and save it as a new clip, or overwrite the old one. The video is copied, not re-encoded, so a cut looks like the original. In H.264 clips, only the first moment is encoded again, so nothing from before the start stays in the file. With the other formats that is not possible, and the window tells you.

<img src="docs/readme/editor.webp" alt="The editor, with a PEAK clip cut to four seconds">

If your friend was too loud, turn them down afterwards. OpenClip records the game, the voice chat, all other sounds and your microphone as separate tracks. Or choose up to four programs yourself: each gets its own track, and other programs are not in the clip. The automatic tracks work only while "Sound device" is "Same as Windows".

<p align="center"><img src="docs/readme/sounds.webp" width="404" alt="Sliders for game, voice chat, other sounds and microphone"></p>

"Copy for Discord" makes a copy that fits under your upload limit and puts it on the clipboard.

### Recording

For more than a clip, press <kbd>Ctrl</kbd> + <kbd>F8</kbd> or click "Record", and do the same to stop. The replay goes on, so you can still save clips in the middle. The recording goes straight to the disk. If the PC crashes or loses power, OpenClip saves the recording at the next start. Only the last seconds can be missing.

Clips are AV1 if your PC can record and play it, and H.264 if not. With an AMD card they are H.264. You can choose H.264, HEVC or AV1 in the settings. H.264 plays everywhere. AV1 and HEVC give a better picture with the same bitrate, but Windows needs an extension from the Microsoft Store to play them. The settings tell you if it is missing.

If you play in 4:3 and your screen stretches the game, choose "Stretch to fill" in the settings. Then the clip looks the same, without black bars at the sides.

### Player

<img src="docs/readme/viewer.webp" alt="A Minecraft clip in the player">

### Popup and tray menu

You get a short sound and this popup when a clip is saved. You can turn both off, and you can choose the corner for the popup.

<p align="center"><img src="docs/readme/popup.webp" width="312" alt="Popup: Clip saved"></p>

While you play, OpenClip is only an icon in the tray. If the recording ever stops, it starts again by itself and tells you.

<p align="center"><img src="docs/readme/tray.webp" width="304" alt="The tray menu"></p>

### Settings

You can set up to four keys, each with its own clip length. "Custom" takes any length from 5 seconds to 10 minutes: move the slider or type it, for example `45` or `1:30`. The middle button and the side buttons of a mouse work too.

With more than one screen, click the one you want to record, or leave it on "Automatic". Then OpenClip records the screen with your game, also while you look at a chat on another one for a short time. Without a game it follows the window you work in.

Turn on "Only the game" to keep the desktop and other windows out of your clips. If you go to another window, the picture stands still until you are back in the game. Messages and other windows over the game are not in the clip. An overlay that draws inside the picture of the game stays visible, such as some frame counters. Without a game there is no clip. The sound does not change: with desktop sound on, you still hear all programs.

Turn on "Only while a game runs" if OpenClip must not work on the desktop. It starts when a game is in front, and goes on while you look at another window. After the game ends, it stays on for the length of your longest clip, so you can still save the last seconds. A recording that you start yourself works without a game too.

If your clips fill the disk, set a "Storage limit". After each new clip, the oldest ones go to the recycle bin until the rest fits. Favorites and everything from the last 24 hours always stay. Files in the recycle bin still need space until you empty it.

<img src="docs/readme/settings.webp" alt="The settings page">

## How light is it?

| | |
|---|---|
| Program | 1.5 MB |
| RAM on a still screen, with an almost empty buffer | 3 MB |
| Replay in memory (30 seconds, 1080p60, default bitrate) | 46 MB at most |
| CPU with full-screen motion and sound at 1080p60 | 2.3 % of one core |

I measured this on Windows 10 with an RTX 4060 Ti and a 1920 x 1080 screen. Longer clips and a higher bitrate need more memory. If that is too much, put the replay on the disk in the settings: then about 6 MB of those 46 stay in memory.

It gets there by leaving the picture on the graphics card until it is encoded, and by encoding nothing while the screen doesn't change. The window is a separate process, so closing it frees its memory.

## Keys

| Key | What it does |
|---|---|
| <kbd>F8</kbd> | Save a clip (you can change this key) |
| <kbd>Ctrl</kbd> + <kbd>F8</kbd> | Start and stop a recording (you can change this key) |
| <kbd>Ctrl</kbd> + <kbd>1</kbd> / <kbd>2</kbd> / <kbd>3</kbd> | Library, editor, settings |
| <kbd>Ctrl</kbd> + <kbd>F</kbd> | Search |
| <kbd>Space</kbd> | Play and pause |
| <kbd>←</kbd> <kbd>→</kbd> | Jump 5 seconds in the player, 1 second in the editor (with <kbd>Shift</kbd>: one picture) |
| <kbd>↑</kbd> <kbd>↓</kbd> | Next or previous clip in the player, loudness in the editor |
| <kbd>E</kbd> | Open the clip in the editor |
| <kbd>F</kbd> | Full screen |
| <kbd>S</kbd> | Split the clip at the playhead in the editor |
| <kbd>Del</kbd> after a split | Remove the part at the playhead |
| Mouse wheel on the timeline | Zoom in and out (with <kbd>Shift</kbd>: move along the clip) |
| <kbd>Ctrl</kbd> + <kbd>S</kbd> | Save the cut |
| <kbd>Ctrl</kbd> + click | Select clips |
| <kbd>Del</kbd> | Delete (it asks first) |
| <kbd>Ctrl</kbd> + <kbd>Z</kbd> | Undo the last change in the editor, or the delete |

## Questions

<details>
<summary>Windows says "Windows protected your PC". Is that normal?</summary><br>

Yes. "Unknown publisher" means I haven't paid for a certificate, and many small programs show the same message.

Only continue if you downloaded the file from this repository or built it yourself. Then click "More info" and "Run anyway".
</details>

<details>
<summary>Why does my antivirus ask about the microphone?</summary><br>

OpenClip records the sound of your PC, and some antivirus programs report that as microphone use. The microphone itself is off until you turn it on in the settings.
</details>

<details>
<summary>What does it keep, and where?</summary><br>

The last seconds of the recorded screen and the desktop sound, in memory. They are gone when you pause or quit. If you choose "On the disk" for the replay, the video goes to a temporary file that Windows deletes when OpenClip ends. A saved clip shows everything that was on the screen, including private messages. With "Only the game" in the settings, it shows only the game.
</details>

<details>
<summary>What is in the log?</summary><br>

OpenClip writes what it does and what goes wrong to `openclip-log.txt`, next to the program. For example: a clip was saved, a sound device went away, the recorder stopped and why. At the top are the things that explain a fault: Windows version, processor, RAM, graphics card and driver, screens and settings.

The names of your games and sound devices are in it. With "Only the game", also the type of a window that hides the game for more than 5 seconds. The names of your clips, your folders and your Windows user name are not. The file stays on your PC and never gets larger than about 1 MB. You can turn it off in the settings with "Log", and "Open folder" next to it shows the file.
</details>

<details>
<summary>What does the Discord status show?</summary><br>

It is off until you turn it on in the settings. Then your Discord profile shows the game that you play, with "Clipping with OpenClip" below it. To find the picture of a game, OpenClip loads the public list of games from Discord, once for each new game. The name of your game is not sent with that question.
</details>

<details>
<summary>OpenClip does not find my game</summary><br>

Start the game, open the settings and click "Add a missing game" in the box "Games". Choose the game there, or choose its file. You can change the name too. New clips then get this name.

OpenClip knows the games of Steam, Epic and other stores, and a list of about 9000 game programs. The list comes from Discord, once per week together with the question for a new version. Your games are not sent. With "Look for updates" off, OpenClip does not load the list.
</details>

<details>
<summary>How do I get a new version?</summary><br>

When there is one, OpenClip shows an "Update" button next to "Save clip". One click downloads it from this repository, replaces the program and starts it again. Your settings and clips stay, but the replay in memory starts from zero.

To find out, it asks GitHub for the newest version when you open the window and once per day. It sends nothing about you or your PC. You can turn this off in the settings with "Look for updates".
</details>

<details>
<summary>Why is a clip up to 2 seconds longer than I set?</summary><br>

A video can only start at a complete picture, and there is one every 2 seconds. OpenClip gives you a little more so you never get less. You can cut it to the exact length in the editor.
</details>

<details>
<summary>How do I remove it?</summary><br>

Turn off "Start with Windows" in the tray menu, click "Quit" and delete the folder. Your clips stay.
</details>

## Building it yourself

You only need this if you want to change the code. Install [Rust](https://rustup.rs) with the MSVC tools, then:

```powershell
git clone https://github.com/m0r1s/openclip.git
cd openclip
cargo build --release
```

The program is `target\release\openclip.exe`.

## Helping out

What helps most right now is a [report from another PC](https://github.com/m0r1s/openclip/issues/new?template=pc-report.yml), also when everything works. For a fault, there is a [form too](https://github.com/m0r1s/openclip/issues/new?template=bug.yml).

For questions and ideas, or if you don't have a GitHub account, come to the [Discord](https://discord.com/invite/2fraBuhe3m).

If you want to change the code, run `cargo test --release` before you open a pull request. If a change makes OpenClip bigger or slower, it needs a good reason and a measurement.

## License

[MIT](LICENSE). The font is Funnel Display ([license](docs/funnel-display-license.txt)) and the icons are Tabler Icons ([license](docs/tabler-license.txt)).

<sub>The clips in the pictures are my own recordings. The games belong to their owners, and OpenClip has no connection with them.</sub>
