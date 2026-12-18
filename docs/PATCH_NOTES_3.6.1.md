# AmericasM 3.6.1

A bug-fix release. No new features.

## Players

- **Crash when other players' cars appear and disappear.** The game could crash when a ped event was sent to a listener that was already gone (#258 and the crash reports that matched it). Dead listeners are now dropped first.
- **Crash loop with the story script.** A game script that was stopped and restarted again and again could fill the script stack and crash the game (the crash reports #278 to #287). A script we stopped is now refused after 3 starts.
- **Game closed after 30 seconds of freezing.** When the game's own watchdog ends a frozen game on purpose, the crash report now says so instead of showing a random crash (#257).
- **Closing the game window is not a crash.** Closing the window, and the close button, are now a clean exit and no longer produce a crash report. Our crash handler also stays ahead of the game's own one, so real crashes are always caught.
- **Smaller crash dumps.** The local dump holds only the crashed thread, is compressed, and is sent only when you press Send this crash. Every crash gets a three-word crash ID.
- **Bug reports** no longer resend an old crash when stall lines made the crash log look newer.
- **Black screen after reconnecting.** The story script's screen fade-out is skipped in multiplayer.
- **Red death screen after reconnecting.** The story's death sequence on your old character is dropped and its red look is stopped.

## Server owners

- **Database shutdown.** The server no longer reports a failed database shutdown when the final flush was only slow.
- **Webhooks.** The status line of a webhook answer is read correctly even when the answer was cut at the 3 second deadline.

## Resource developers

- **Database calls.** The call allowance is refilled before state-bag listeners and RPC callbacks run, and the error now names the limit that is actually in force.
- **API docs.** `sdk.json` types and the `SubmitShopAppearance` patch table match the code (#265).

## Thanks

- @Dom-in for the API docs fix (#265).
- @LeonardoFangueiro for the webhook, database call and test fixes (#273-#276).
