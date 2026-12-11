// Which player reads this book.
//
// Desktop, macOS, Windows and the plain browser use the web Player: one <audio> element
// per part, the next two preloaded, the system media session for lock-screen controls.
//
// Android uses the native queue player (vendor/tauri-plugin-native-audio, Media3
// ExoPlayer in a foreground service): the web view pauses <audio> as soon as the screen
// turns off, so a read-aloud app has to play natively there. `queue-player.js` gives the
// native queue the same surface as the web Player, so reader.js and controls.js do not
// care which one they got.
import { Player } from './player.js';
import { NATIVE_QUEUE_AVAILABLE } from './native-player.js';
import { QueuePlayer } from './queue-player.js';

export const playerKind = NATIVE_QUEUE_AVAILABLE ? 'native-queue' : 'html-audio';

export function makePlayer() {
  return NATIVE_QUEUE_AVAILABLE ? new QueuePlayer() : new Player();
}
