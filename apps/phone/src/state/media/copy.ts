export const PICTURE_IN_PICTURE_COPY = {
  title: "Picture in Picture",
  keepsPlaying: "Keep playing in the background",
  keepsPlayingFooter: "Videos and music keep playing when you switch tabs or leave Ardia.",
  miniPlayer: "Mini player",
  miniPlayerFooter: "Shows what’s playing on other tabs. Tap it to go back.",
  everySpace: "Show in every space",
  everySpaceFooter: "Not only in the space that’s playing.",
  automatic: "Automatic Picture in Picture",
  automaticFooter: "A video playing full screen floats when you leave Ardia.",
  skipLength: "Skip length",
  skipLengthFooter: "How far the skip buttons move.",
  seconds: (seconds: number) => `${seconds} seconds`,
} as const;

export const MINI_PLAYER_WORDS = {
  play: "Play",
  pause: "Pause",
  back: (seconds: number) => `Back ${seconds} seconds`,
  forward: (seconds: number) => `Forward ${seconds} seconds`,
  previous: "Previous",
  next: "Next",
  pictureInPicture: "Picture in Picture",
  leavePictureInPicture: "Back from Picture in Picture",
  close: "Close Mini Player",
  open: (title: string) => `Now playing: ${title}`,
  openHint: "Goes to its tab.",
} as const;
