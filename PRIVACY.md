# Privacy policy of OpenClip

Last changed: January 1, 2027. It applies to OpenClip 0.4.0.

OpenClip has no account, no ads, no analytics and no server of its own. I don't get your clips, your sound, your log or any other data from the program.

## What OpenClip records

- **Your screen and the sound of your PC.** Unless you pause it, OpenClip keeps the last few seconds so you can save them as a clip. With "Only while a game runs" in the settings, it waits until a game comes to the front. It goes on while you look at another window, and stops a little after you close the game, once the length of your longest clip has passed. A recording you start yourself also turns it on, even without a game, unless "Only the game" is on. Longer recordings only start when you start them, with the key, the "Record" button or the menu of the tray icon.
- **Voice chat.** The people you talk to, for example in Discord, are part of the sound of your PC. Let them know that you record.
- **Your microphone.** This is off until you turn it on.

A clip shows everything that was on the screen, including private messages. With "Only the game" in the settings, the picture shows only the game.

## What stays on your PC

- **The last seconds** sit in memory and are gone when you pause or quit. If you choose "On the disk" in the settings, the video goes to a temporary file that Windows deletes when OpenClip ends.
- **Clips and recordings** go to the folder you choose and stay there until you delete them. If you set a storage limit, OpenClip moves the oldest ones to the recycle bin when it's full. Your favorites, everything from the last 24 hours and videos from other programs stay. Each clip also keeps the name of its game.
- **Copies for Discord** are in your temporary folder, and old ones are removed when you make a new one. OpenClip only puts the copy on your clipboard, so nothing is sent until you paste it somewhere.
- **Settings and lists** are in text files next to the program: your settings, your favorites, known games and the addresses of game pictures.
- **The log** is `openclip-log.txt`, next to the program. It notes what OpenClip does and what goes wrong, the names of your games and sound devices, and facts about your PC such as the Windows version, processor, RAM, graphics card, screens and settings. OpenClip never sends it. The log is on by default, and "Log" in the settings turns it off.

To find your game, OpenClip looks at the programs that are running and the games you have installed. That all happens on your PC.

## When OpenClip goes online

OpenClip never uploads clips, recordings or sound. It only goes online for these three things:

- **Updates, from GitHub.** OpenClip asks GitHub for the newest version a minute after it starts, once per day after that, and when you open the window. It only downloads that version if you click "Update". These checks are on by default, and "Look for updates" in the settings turns them off. You can still check by hand there.
- **The list of games, from Discord.** About once per week, OpenClip loads a public list of games. Your games are not sent. "Look for updates" turns this off too, but if you turn on the Discord status, it loads the same list when it needs the picture of a game.
- **The Discord status.** This is off until you turn it on. Then OpenClip tells the Discord program on your PC which game you play, when it started and where its picture is, and Discord shows that on your profile. The picture comes from the same public list. If your game is in the list without a picture, OpenClip asks Discord for the page of that game, so Discord can see which game it is.

Like any website you visit, GitHub and Discord see your IP address when OpenClip connects to them. What they do with it is in their own policies: [GitHub](https://docs.github.com/en/site-policy/privacy-policies/github-general-privacy-statement) and [Discord](https://discord.com/privacy).

If you report a problem on GitHub or Discord, I see what you write and the files you add, and so can everyone else there. Have a look at your log before you share it.

## How to delete your data

Delete your clips in OpenClip or in their folder, then empty the recycle bin. To remove the rest, turn off "Start with Windows" in the tray menu, click "Quit" and delete the program and its text files. Copies for Discord are in the folder `OpenClip` in your temporary folder (`%TEMP%`).

## Changes and questions

If OpenClip starts to handle data differently, I'll update this page. You can see every change in the [history of this file](https://github.com/m0r1s/openclip/commits/main/PRIVACY.md).

For questions, open an [issue](https://github.com/m0r1s/openclip/issues) or come to the [Discord](https://discord.com/invite/2fraBuhe3m).
