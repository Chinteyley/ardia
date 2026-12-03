import { requireNativeView } from "expo";
import { requireOptionalNativeModule } from "expo-modules-core";
import { createElement, type ComponentType } from "react";
import type { Subscription } from "./pageTypes";

export type BrowseForMeOutcome = "chatgpt" | "on_device" | "needs_chatgpt" | "failed";

export type ChatGPTModelChoice = { slug: string; name: string; efforts: string[]; defaultEffort: string | null };

export type ChatGPTAccountState = {
  connected: boolean;
  label: string | null;
  signingIn: boolean;
  problem: string | null;
  model: string | null;
  effort: string | null;
  models: ChatGPTModelChoice[];
};

export type TalkToMeDownload =
  | { kind: "checking" }
  | { kind: "absent"; bytes: number }
  | { kind: "downloading"; fraction: number }
  | { kind: "ready"; bytes: number }
  | { kind: "failed"; message: string };

export type TalkToMeState = {
  on: boolean;
  voice: string;
  speed: number;
  sampling: string | null;
  download: TalkToMeDownload;
  voices: { name: string; accent: string }[];
  speeds: number[];
};

export type BrowseForMeEvent =
  | { name: "openSource"; url: string }
  | { name: "searchWeb"; query: string }
  | { name: "openLink"; url: string }
  | { name: "closed" }
  | { name: "settled"; outcome: BrowseForMeOutcome; chatGPTFellBack: boolean; geminiNanoMissing?: string | null; rewroteAfterGeminiNanoDownload?: boolean; refusedPrivateAddress?: boolean }
  | { name: "talkToMe"; count: string }
  | { name: "talkToMeState"; state: TalkToMeState }
  | { name: "account"; connected: boolean; account?: ChatGPTAccountState };

type BrowseForMeNative = {
  isConnected(): Promise<boolean>;
  open(query: string): Promise<void>;
  account?(): Promise<ChatGPTAccountState>;
  connect?(): Promise<boolean>;
  disconnect?(): Promise<void>;
  chooseModel?(slug: string): Promise<void>;
  chooseEffort?(effort: string | null): Promise<void>;
  clearProblem?(): Promise<void>;
  openUsage?(): Promise<void>;
  talkToMe?(): Promise<TalkToMeState>;
  setTalkToMeOn?(on: boolean): Promise<void>;
  downloadTalkToMeVoice?(): Promise<void>;
  cancelTalkToMeVoice?(): Promise<void>;
  removeTalkToMeVoice?(): Promise<void>;
  setTalkToMeSpeed?(speed: number): Promise<void>;
  sampleTalkToMeVoice?(name: string): Promise<void>;
  talkToMeNotices?(): Promise<string | null>;
  addListener(eventName: "onBrowseForMe", listener: (event: BrowseForMeEvent) => void): Subscription;
};

const BROWSE_FOR_ME_MODULE = "ArdiaPhoneBrowseForMe";

const native = () => requireOptionalNativeModule<BrowseForMeNative>(BROWSE_FOR_ME_MODULE);

export const browseForMe = {
  available: (): boolean => native() !== null,
  isConnected: async (): Promise<boolean> => (await native()?.isConnected()) ?? false,
  open: async (query: string): Promise<void> => {
    await native()?.open(query);
  },
  managesAccountInJS: (): boolean => typeof native()?.account === "function",
  account: async (): Promise<ChatGPTAccountState | null> => (await native()?.account?.()) ?? null,
  connect: async (): Promise<boolean> => (await native()?.connect?.()) ?? false,
  disconnect: async (): Promise<void> => {
    await native()?.disconnect?.();
  },
  chooseModel: async (slug: string): Promise<void> => {
    await native()?.chooseModel?.(slug);
  },
  chooseEffort: async (effort: string | null): Promise<void> => {
    await native()?.chooseEffort?.(effort);
  },
  clearProblem: async (): Promise<void> => {
    await native()?.clearProblem?.();
  },
  openUsage: async (): Promise<void> => {
    await native()?.openUsage?.();
  },
  addListener: (listener: (event: BrowseForMeEvent) => void): Subscription => native()?.addListener("onBrowseForMe", listener) ?? { remove() {} },
  talkToMe: {
    offered: (): boolean => typeof native()?.talkToMe === "function",
    state: async (): Promise<TalkToMeState | null> => (await native()?.talkToMe?.()) ?? null,
    setOn: async (on: boolean): Promise<void> => {
      await native()?.setTalkToMeOn?.(on);
    },
    download: async (): Promise<void> => {
      await native()?.downloadTalkToMeVoice?.();
    },
    cancel: async (): Promise<void> => {
      await native()?.cancelTalkToMeVoice?.();
    },
    remove: async (): Promise<void> => {
      await native()?.removeTalkToMeVoice?.();
    },
    setSpeed: async (speed: number): Promise<void> => {
      await native()?.setTalkToMeSpeed?.(speed);
    },
    sample: async (name: string): Promise<void> => {
      await native()?.sampleTalkToMeVoice?.(name);
    },
    notices: async (): Promise<string | null> => (await native()?.talkToMeNotices?.()) ?? null,
  },
};

let settingsView: ComponentType<{ testID?: string }> | undefined;

export function BrowseForMeSettings({ testID }: { testID?: string }) {
  if (!browseForMe.available()) return null;
  settingsView ??= requireNativeView<{ testID?: string }>(BROWSE_FOR_ME_MODULE, "BrowseForMeSettingsView");
  return createElement(settingsView, { testID });
}
