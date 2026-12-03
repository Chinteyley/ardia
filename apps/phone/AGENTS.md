# Phone: iPhone and Android

Rules for `apps/phone` and `packages/phone`. The root `AGENTS.md` still applies; the phone's architecture and
tooling are in `docs/phone.md`.

## Both phones get the same features
- **Every feature and fix reaches iPhone and Android.** Code in `apps/phone/src` is shared, so it is on both by
  default. When a change needs native code, write the Swift (`packages/phone/ios`, `apps/phone/ios`) and the Kotlin
  (`packages/phone/android`, `apps/phone/android`) in the same PR.
- **The implementation may differ, the feature may not.** Each phone uses its own native pieces where it has them.
  What the user can do, and what it remembers, is the same on both.
- **Check it on both phones** (a simulator or a real phone each) before calling it done.
- **When one phone can't follow in the same PR,** say so in the PR description, open an issue for the other phone,
  and add a row to "Known gaps" below. Delete the row in the PR that closes the gap.
- **Read "Known gaps" before starting phone work.** When your change touches an area with a gap, close the gap as
  part of it when that is reasonable.

## Known gaps
From a source read on 2026-12-01 (commit 2743a60388), not from running the apps. Check a row on a phone before
building from it.

On iPhone, missing on Android:

| Feature | Android today |
|---|---|
| Sync with the Mac: synced tabs, Spaces, Send to Your Mac, the Mac's tabs widget (#5710) | built, but off in release builds (`SyncOffer.kt`, lab builds only) |
| Play from the system media controls after a pause (#6269) | Pause, Stop, skip, next and previous while something plays; the controls leave 30 s after the sound stops |
| Page Zoom that scales the whole page (#5711) | scales text only (`pageZoomScalesTextOnly`) |
| Clearing cookies and cache for a time range | all time only; history follows the range |
| Incognito on every phone | needs a System WebView with profiles, else it asks for a WebView update |
| Open and archived tabs in system search (#5712) | absent |

On Android, missing on iPhone:

| Feature | iPhone today |
|---|---|
| Download notifications with Cancel and Retry | progress inside the app only |

Waiting on the owner (the other phone may have no way to match):
- Handoff of the current page between iPhone and Mac.
- Search and Voice Search widgets on the Lock Screen.
- Checking for and installing updates inside the app (Android); iPhone updates through TestFlight and the App Store.
- Assistant phrases for search, voice search, Incognito and opening a link (#5713). Google's assistant reads an app's
  actions only from a Google Play listing, and Ardia for Android ships as an APK. Automation apps can already start
  all four through the `ardia://` links and `WEB_SEARCH`.

## Intended differences
These are decided and are not gaps:
- iPhone uses the system context menus and action sheets; Android draws its own menus.
- Pinch to Summarize and Browse for Me use Apple Intelligence on iPhone, and Gemini Nano or the user's connected
  ChatGPT plan on Android.
- Material You is Android's own.
- Liquid Glass is drawn differently on each phone; the look is the same.
- Control Center controls on iPhone are Quick Settings tiles on Android.
- Full Page screenshots on iPhone is Capture more on Android.
