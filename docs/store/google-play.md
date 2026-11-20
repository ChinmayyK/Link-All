# Google Play listing: Link All – Phone & Computer

Paste each field into Play Console › Grow › Store presence › Main store
listing. Written for the **play** build: see the notes at the end for what it
must not claim.

## App name (30 max)
Link All – Phone & Computer

## Short description (80 max)
Continuity for every OS: one clipboard, files, alerts on Windows, Mac, Linux.

## Full description (4000 max)
Link All brings continuity to every operating system. Your Android phone works hand in hand with your Windows PC, Mac and Linux machine, in any mix, the way devices from a single company usually only do with each other.

Copy on your phone and paste on your computer. Share a photo or a whole folder to your PC from any app. When your phone rings, your computer shows who is calling, and your notifications appear on your desktop. From the phone, browse the folders your computers share and fetch the file you need.

Everything travels straight over your Wi-Fi, LAN or hotspot, encrypted end to end. No cloud, no account, no tracking. Nothing you copy or send ever leaves the devices you paired.

ONE CLIPBOARD
• Copy text, links or images on any device and paste on any other.
• A searchable history of what you shared, with pinning.
• Passwords, one-time codes, card numbers and API keys stay on the device they were copied on.

FILES AND FOLDERS
• Send files or whole folders to your computers, and receive theirs.
• Share straight from any app's share menu, with your connected computers listed first.
• Transfers show live progress and resume after a dropped connection.

YOUR PHONE ON YOUR COMPUTER
• Notifications appear on your computer as they arrive. Leave out any app you like.
• Incoming calls show who is calling.
• Your computer shows the phone's battery and free space.

YOUR COMPUTERS ON YOUR PHONE
• Browse, search and preview the files a computer shares, then download just the one you need. Each computer decides whether to allow it.

SIMPLE AND PRIVATE
• Pair once by confirming the same PIN on both screens, or by scanning a QR code.
• Everything is encrypted end to end, directly between your devices.
• Light and dark themes, and a home screen widget.
• Free and open source: github.com/ChinmayyK/Link-All

Link All for Windows is on the Microsoft Store. Get it for Mac and Linux at linkall.chinmaykudalkar.com.

## Category
Tools

## Tags (pick up to 5 in Play Console)
Productivity, Tools, File transfer, Clipboard, Utilities

## Contact details
Website: https://linkall.chinmaykudalkar.com
Email: your support address
Privacy policy: https://linkall.chinmaykudalkar.com/privacy
Build the page with `LINKALL_SUPPORT_EMAIL=<address> python3 scripts/privacy-html.py`
(writes `docs/store/privacy.html` from `privacy-policy.md`) and host it there.

## Graphics
- App icon: 512×512 PNG (docs/store/google-play/icon-512.png)
- Feature graphic: 1024×500 (docs/store/google-play/feature-graphic.png)
- Phone screenshots: docs/store/google-play/phone-*.png (1080×1920, in file-name order)

## Data safety form (answers for the play build)
- Data collected: none. Data shared: none. Link All has no server; data moves only between the user's own paired devices on their network.
- Encrypted in transit: yes.
- Users can request deletion: not applicable (nothing is collected); uninstalling removes local data.
- Notification access: used to show the phone's notifications and the caller's name on the user's paired computers. Not collected or sent anywhere else.

## Claims to keep out (the play build doesn't do these)
- Answering or declining calls from the computer.
- SMS one-time code forwarding.
- A computer browsing the phone's files.
These need the Android build from the website; mention them only as "more on the website", never as Play features.

## Play Console declarations (App content)
- **Foreground service, type `connectedDevice`** (`LinkAllService`): keeps the
  encrypted connection to the user's paired computers open so the clipboard,
  files and notifications keep syncing with the screen off. Demo video: pair a
  computer, lock the phone, copy text on the computer, unlock and paste.
  The manifest declares `FOREGROUND_SERVICE_CONNECTED_DEVICE`; the service
  type is `connectedDevice` in `AndroidManifest.xml` and in `startForeground`.
- **Notification access** (`LinkAllNotificationListener`): shows the phone's
  notifications and a caller's name on the user's own paired computers. Show
  the in-app disclosure before sending the user to the system setting.
- **Phone state** (`READ_PHONE_STATE`): tells a paired computer that a call is
  ringing or ended. The play build has no call log, contacts or answer-call
  access.
- **Notifications** (`POST_NOTIFICATIONS`): the service notification, pairing
  requests and transfer progress.
- Not in the play build, so no declaration is needed: SMS, call log,
  `MANAGE_EXTERNAL_STORAGE`, photo and video access, contacts, full-screen
  intents, battery-optimisation request, the accessibility service.

## Before every upload
1. Raise `versionCode` in `platforms/android/app/build.gradle`
   (`scripts/bump-version.sh` keeps the versions consistent).
2. Build the native libraries with `scripts/build-android.sh`. Gradle refuses a
   64-bit library that is not 16 KB page aligned, which Play requires.
3. Sign with the release keystore (`LINKALL_KEYSTORE`, `LINKALL_STORE_PASSWORD`,
   `LINKALL_KEY_ALIAS`, `LINKALL_KEY_PASSWORD`). Without them the bundle is
   signed with the public debug key and Play rejects it.
4. `./gradlew :app:lintPlayRelease :app:bundlePlayRelease`. Upload
   `app/build/outputs/bundle/playRelease/app-play-release.aab`.
5. Check the packaged libraries are 16 KB aligned and the build is not
   debuggable (build-tools 35 or newer):
   `zipalign -c -P 16 -v 4 app/build/outputs/apk/play/release/app-play-release.apk`
   should end with `Verification successful`, and
   `aapt2 dump badging <that apk> | grep -E "debuggable|native-code"` should show
   no `debuggable` and all of `arm64-v8a`, `armeabi-v7a`, `x86_64`.
6. Upload `mapping.txt` from `app/build/outputs/mapping/playRelease/` so crash
   reports are readable.
