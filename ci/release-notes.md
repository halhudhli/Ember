EMBER Phase 4 (0.5.0-phase4, app.ember.player, arm64-v8a, minSdk 35).

Live TV: user-added M3U / Xtream / Stalker playlists (credentials only
in the Keystore-encrypted vault, never logged or in the repo),
channels/groups/search/favorites, XMLTV + short-EPG now/next guide,
logos via the poster scheduler, playback on the proven
mediacodec_embed path. Health check is opt-in: Xtream/Stalker exactly
1 concurrent probe, never during playback, delay between probes, and
403/429/451 refusal stops the whole run to protect the account.

Upcoming: countdown/calendar for library episodes and movies (TMDB,
Arabic labels, finale flags), series status, release notifications
(incl. followed actors from the actor page) via inexact alarms, tap a
release to add it to the calendar, AniList seasonal anime. Toggles for
live TV, health check and notifications; perf-lab marks for live and
upcoming fetch times. No TMDB key: countdown explains itself, AniList
still works.

Test on the MagicPad 3: add a playlist in البث المباشر, browse groups,
search, favorite a channel, play it; open القادم, enable notifications,
follow an actor, tap a release for the calendar.
