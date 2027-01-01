# Privacy policy of OpenClip

Last changed: January 1, 2027. It applies to OpenClip 0.4.0.

OpenClip has no account, no ads, no analytics and no server of its own. I don't get your clips, your sound, your log or any other data from the program.

## What OpenClip records

- **Your screen and the sound of your PC.** While OpenClip runs and is not paused, it keeps the last seconds so you can save them as a clip. A recording starts when you press its key.
- **Voice chat.** The sound of your PC includes the people you talk to, for example in Discord. Tell them if you record.
- **Your microphone.** Only if you turn it on. It is off by default.

A clip shows everything that was on the screen, including private messages. With "Only the game" in the settings, the picture shows only the game.

## What stays on your PC

- **The last seconds** are in memory and are gone when you pause or quit. If you choose "On the disk" in the settings, the video goes to a temporary file that Windows deletes when OpenClip ends.
- **Clips and recordings** are in the folder that you choose. They stay until you delete them, or until the storage limit that you set moves old ones to the recycle bin. OpenClip also saves the name of the game with each clip.
- **Copies for Discord** are in your temporary folder. OpenClip removes old copies when it makes a new one. It does not send the copy. You decide where you paste it.
- **Settings and lists** are in text files next to the program: your settings, your favorites, known games and the addresses of game pictures.
- **The log** is `openclip-log.txt`, next to the program. It has events, faults, facts about your PC (such as Windows version, processor, RAM, graphics card, screens and settings) and the names of your games and sound devices. It is on by default, and you can turn it off with "Log" in the settings. OpenClip never sends it.

To find your game, OpenClip looks at the programs that run and at the games that are installed. This happens on your PC.

## When OpenClip goes online

OpenClip never uploads clips, recordings or sound. It goes online only for this:

- **Updates, from GitHub.** OpenClip asks GitHub for the newest version when you open the window and once per day. It downloads a new version only when you click "Update". The daily check and the check when you open the window are on by default. You can turn them off with "Look for updates" in the settings. You can still ask by hand there.
- **The list of games, from Discord.** About once per week, OpenClip loads a public list of games. Your games are not sent. "Look for updates" turns this off too.
- **The Discord status.** It is off by default. If you turn it on, OpenClip gives the name of your game, the time it started and the address of its picture to the Discord program on your PC. Discord then shows this on your profile. To find the picture, OpenClip loads the public list of games from Discord. If the list has no picture for your game, OpenClip asks Discord for the page of that game, so Discord can see which game it is.

GitHub and Discord see your IP address when OpenClip connects to them, as with every connection to the internet. Their own policies apply: [GitHub](https://docs.github.com/en/site-policy/privacy-policies/github-general-privacy-statement) and [Discord](https://discord.com/privacy).

If you report a fault on GitHub or Discord, I see what you write and the files that you add. Look at your log before you share it.

## How to delete your data

Delete your clips in OpenClip or in their folder, then empty the recycle bin. To remove the rest, turn off "Start with Windows" in the tray menu, click "Quit" and delete the program and its text files. Copies for Discord are in the folder `OpenClip` in your temporary folder (`%TEMP%`).

## Changes and questions

If OpenClip starts to handle data in another way, I will change this page. The [history of this file](https://github.com/m0r1s/openclip/commits/main/PRIVACY.md) shows each change.

For questions, open an [issue](https://github.com/m0r1s/openclip/issues) or come to the [Discord](https://discord.com/invite/2fraBuhe3m).
