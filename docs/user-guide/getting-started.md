# Getting started

## What is OneUpDrive?
OneUpDrive is a replacement for the OneDrive app on Windows. Your files stay in your normal OneDrive account (onedrive.com and the phone apps keep working), but the program on your PC that keeps everything in sync is lighter, more careful and more under your control.

## What you'll need
* Windows 10 (version 1809 or newer) or Windows 11, 64-bit
* A **personal** Microsoft account with OneDrive (work and school accounts aren't supported)
* A web browser, for signing in
* Your files on an NTFS drive (most PCs)

## Installing
Download the installer from the project's [releases page](https://github.com/rfdpro/oneupdrive/releases/latest) and run it: `OneUpDrive.App-stable-Setup.exe`, or `OneUpDrive.App-preview-Setup.exe` for a preview. It installs for you alone, with no administrator rights, and appears in the Start menu as **OneUpDrive**. Windows SmartScreen may warn about the installer: select **More info**, then **Run anyway**.

## Setting up
When it's installed, OneUpDrive starts and its window opens on **Set up**:

1. **Sign in** with your Microsoft account. Your browser opens and asks which account to use; OneUpDrive never sees your password. The page then shows which account signed in; **Use another account** starts again.
2. **Choose folders**: one on this PC and one in OneDrive to keep the same as it. A new folder of its own on this PC is suggested (it's created for you). Use `/` for the OneDrive folder to sync all of your OneDrive. To switch from the OneDrive app, see [Moving over](migrating-from-onedrive.md): don't pick the OneDrive app's folder, OneUpDrive refuses a folder another program syncs.
3. **Exclude**: what to leave out of syncing (**Developer folders** skips programmers' build folders such as `node_modules`; **Nothing** skips none). You can change this later on the **Files** page.
4. **Files On-Demand**: when on, OneDrive files appear here but download only when you open them. Also **Start with Windows**, on unless you turn it off.
5. **Look at the preview.** Select **Preview**. It shows what the first sync would do, with totals such as "online-only 1180, upload 3". Use **Next** and **Previous** to read all pages of the comparison. Under **Choose initial files**, select local-only files or folders to upload; unselected items stay on this PC. Clear a cloud-only item to leave it in OneDrive. Folder choices include their listed contents. Select **Preview** again after changing choices. The report also says which changes depend on later rounds. Nothing changes until you select **Start syncing**.

After that it runs quietly in the background, and the window shows your files on its **Files** page. The [OneUpDrive icon](tray-icon.md) in the corner of the taskbar shows what it's doing, and its menu has everything you need day to day. The [settings window](settings-window.md) has the rest.

Coming from the OneDrive app? Read [Moving over from the OneDrive app](migrating-from-onedrive.md) first. Unfamiliar words are in [Words used in this guide](glossary.md).

## Shortcuts to your old OneDrive folder
Shortcuts made while the OneDrive app ran break after you switch:
* **Started in a new folder:** they still point into the old `OneDrive` folder.
* **Moved over:** the path is right, but Windows can't open the shortcut any more. It was saved through the OneDrive app's entry in Explorer, which is removed when the app is unlinked.

To fix them, open **General → Update shortcuts to use OneUpDrive folder** and select **Search**. It checks the Desktop, Start menu and taskbar. **Update** fixes every shortcut listed; **Undo** restores them.

It only changes shortcuts whose file or folder is in your synced folder now. Shortcuts stored inside a synced folder are skipped, because changing them would change OneDrive too.

After setup, the window opens this section by itself if it finds any.

Command line: `oneup shortcuts` lists, `--fix` updates, `--undo` restores. `--from "D:\OneDrive"` names the old folder if it wasn't `%USERPROFILE%\OneDrive`.

## Updates
Installing puts `oneup` on your `PATH`. Open a new terminal to use it.

On a signed installation, OneUpDrive checks for updates shortly after starting and about once a day after that. If a check fails or your network settings block it, OneUpDrive retries after 30 minutes. Automatic checks wait while you're working offline or using a metered connection or one with a data budget. **Check now** can download an update on those connections. See [Slow and metered connections](slow-and-metered-networks.md).

OneUpDrive verifies that the update is signed by the same publisher as your installed copy. It installs the update when sync is idle and your vaults are locked. To install a ready update now, choose **Install update…** from the OneUpDrive icon's menu. If you built OneUpDrive yourself, install each new version yourself.

In **Settings > General > Updates**, use **Check now** to look for a release. Turn off **Install updates automatically** to check and install on demand. Turn on **Get previews** to receive preview and stable releases. If you leave **Get previews** at its default, it follows the installed release channel.

From the command line, `oneup updates` shows your settings. Use `--auto on|off` or `--channel stable|preview` to change them. Use `--check` to look for a release now.

## Uninstalling
Windows Settings → Apps → OneUpDrive → Uninstall. Syncing stops first, for every account. Files that were only online leave your PC (they're still in OneDrive); every file that was on your PC stays, and so do your settings, in case you install it again.

## Your data comes first
OneUpDrive never deletes anything without clear evidence that you meant to, checks every file it transfers, keeps both copies when there's a conflict, and makes a **safety stop** (it stops and asks) if it ever sees many deletions at once or files that suddenly look encrypted. [Read more](syncing.md#nothing-is-lost).
