EMBER Phase 3 (0.4.1-phase3, app.ember.player, arm64-v8a, minSdk 35).

Title page streams in sections over an instant preview: TMDB details
(one request: credits, videos, images, Saudi providers, external ids,
similar, recommendations, keywords), cast/company/network pages,
media centre with fullscreen viewer, trailers (external player),
season/episode TMDB ratings, collection parts, where-to-watch (SA,
JustWatch attribution), more-about, and local notes / watched-
elsewhere / my-rating (per profile, on-device only). Optional
MDBList + OMDb keys (Keystore-encrypted, masked) add IMDb / Rotten
Tomatoes / Metacritic chips; missing ratings stay hidden. Home gains
because-you-watched and unfinished rows. No TMDB key: sections hide,
addon data still renders, app fully works.

Player stays in the :bench process (isolation); mediacodec_embed
only, no frame-copy path. Test on the MagicPad 3: open a title
(preview instant, sections stream), tap cast/company/media/trailer/
provider/similar, back through each, add MDBList/OMDb keys in
Settings and reopen a title for rating chips.

Player gaps: embedded subtitles render in Slint (mpv sub-text),
track sheet with current audio/subtitle/speed labels, speed reset
fixed, subtitle offset ±0.5s for sidecar+embedded, seek preview
timestamp/delta + chapter ticks (no thumbnails), per-series
playback memory, audio focus + media session + mediaPlayback
foreground service, picture-in-picture with remote actions, stream
mode hides bench tools/HUD, finished state with local progress
shared back to continue watching (no Nuvio write-back yet).
