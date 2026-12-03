import type { TalkToMeDownload } from "../../platform/browseForMe";

const EFFORT_NAMES: Record<string, string> = { none: "None", minimal: "Minimal", low: "Low", medium: "Medium", high: "High", xhigh: "Extra High" };

export const chatGPTEffortName = (effort: string) => EFFORT_NAMES[effort] ?? effort.charAt(0).toUpperCase() + effort.slice(1);

export const browseForMeSubtitle = (connected: boolean) =>
  connected
    ? "Answers come from your ChatGPT plan. When it can’t answer, Gemini Nano writes them on this phone if it has it."
    : "Answers are written on this phone by Gemini Nano where your phone has it. On other phones, Browse for Me needs your ChatGPT Plus or Pro plan.";

export const browseForMeRowValue = (connected: boolean) => (connected ? "ChatGPT" : "On This Phone");

const MEGABYTE = 1_000_000;

export const talkToMeSize = (bytes: number) => (bytes >= MEGABYTE ? `${(bytes / MEGABYTE).toFixed(1)} MB` : `${Math.max(1, Math.round(bytes / 1000))} KB`);

export const talkToMeSpeedLabel = (speed: number) => `${Number(speed.toFixed(2))}×`;

export function talkToMeFooter(on: boolean, download: TalkToMeDownload) {
  const parts = ["When an answer is done, the bar at its end plays it out loud, or hold your phone to your ear to listen. Phonon, an on-device voice, speaks it on this phone, and nothing you hear leaves it."];
  if (!on && download.kind !== "ready") parts.push(download.kind === "absent" ? `Turning it on downloads the voice (${talkToMeSize(download.bytes)}).` : "Turning it on downloads the voice.");
  parts.push("English only for now: answers in other languages aren’t read aloud.");
  return parts.join(" ");
}
