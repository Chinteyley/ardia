import { createContext, useContext, useMemo, useState, type ComponentProps, type ReactNode, type Ref } from "react";
import { Platform, Pressable, StyleSheet, View, type StyleProp, type ViewInstance, type ViewStyle } from "react-native";
import { Gesture, GestureDetector } from "react-native-gesture-handler";
import Animated, { useAnimatedStyle, useSharedValue, type SharedValue } from "react-native-reanimated";
import { type PressKind } from "./pressFeedback";
import { screenReaderActions } from "./screenReaderActions";
import { useTheme } from "./theme";
import { ink, press } from "./tokens";

type Props = {
  label: string;
  hint?: string;
  value?: string;
  longPressLabel?: string;
  actions?: { name: string; label: string; run: () => void }[];
  onPress: () => void;
  onLongPress?: () => void;
  onPressIn?: () => void;
  disabled?: boolean;
  checked?: boolean;
  busy?: boolean;
  grow?: boolean;
  kind?: PressKind;
  dims?: PressDims;
  round?: boolean;
  ref?: Ref<ViewInstance>;
  style?: StyleProp<ViewStyle>;
  children: ReactNode;
};

export type PressDims = "button" | "glyph";

const HeldDown = createContext<SharedValue<number> | null>(null);

const SYSTEM_SQUARE_FOCUS_OFF = { color: "transparent", foreground: true } as const;

const PRESSED_OPACITY: Record<Exclude<PressKind, "row">, number> = { text: press.textOpacity, icon: press.iconOpacity, filled: press.filledOpacity };

export function pressedOpacity(kind: Exclude<PressKind, "row">, held: number): number {
  "worklet";
  return 1 - (1 - PRESSED_OPACITY[kind]) * held;
}

export function usePressTouch(testID: string, disabled: boolean) {
  const held = useSharedValue(0);
  const touch = useMemo(
    () =>
      Gesture.Manual()
        .withTestId(testID)
        .enabled(!disabled)
        .shouldCancelWhenOutside(true)
        .onTouchesDown(() => {
          held.value = 1;
        })
        .onTouchesUp((_event, manager) => {
          held.value = 0;
          manager.fail();
        })
        .onTouchesCancelled((_event, manager) => {
          held.value = 0;
          manager.fail();
        })
        .onFinalize(() => {
          held.value = 0;
        }),
    [held, testID, disabled],
  );
  return { held, touch };
}

export function PressInPlace({ label, hint, value, longPressLabel, actions, onPress, onLongPress, onPressIn, disabled = false, checked, busy, grow, kind = "icon", dims = "button", round = false, ref, style, children }: Props) {
  const { rowPressed } = useTheme();
  const drawsRoundFocus = round && Platform.OS === "android";
  const [keyboardFocused, setKeyboardFocused] = useState(false);
  const { held, touch } = usePressTouch(`pressInPlace:${label}`, disabled);
  const dimsButton = dims === "button";
  const rowLook = useAnimatedStyle(() => (dimsButton && kind === "row" ? { backgroundColor: !disabled && held.value ? rowPressed : ink.clear } : {}), [disabled, dimsButton, kind, rowPressed]);
  const buttonLook = useAnimatedStyle(() => (dimsButton && kind !== "row" ? { opacity: pressedOpacity(kind, disabled ? 0 : held.value) } : {}), [disabled, dimsButton, kind]);
  const exposed = actions
    ? screenReaderActions([{ name: "activate", run: onPress }, ...(onLongPress ? [{ name: "longpress", label: longPressLabel, run: onLongPress }] : []), ...actions])
    : {};
  return (
    <Pressable
      ref={ref}
      accessibilityRole={checked === undefined ? "button" : "switch"}
      accessibilityLabel={label}
      accessibilityHint={hint}
      accessibilityValue={value ? { text: value } : undefined}
      {...exposed}
      accessibilityState={{ disabled, ...(checked === undefined ? null : { checked }), ...(busy === undefined ? null : { busy }) }}
      disabled={disabled}
      style={grow ? styles.grow : undefined}
      onPress={onPress}
      onLongPress={onLongPress}
      onPressIn={onPressIn}
      android_ripple={drawsRoundFocus ? SYSTEM_SQUARE_FOCUS_OFF : undefined}
      onFocus={drawsRoundFocus ? () => setKeyboardFocused(true) : undefined}
      onBlur={drawsRoundFocus ? () => setKeyboardFocused(false) : undefined}
    >
      <GestureDetector gesture={touch}>
        <Animated.View testID="pressInPlaceFace" collapsable={false} style={[style, rowLook, buttonLook]}>
          <HeldDown.Provider value={dimsButton ? null : held}>{children}</HeldDown.Provider>
          {drawsRoundFocus && keyboardFocused ? <View testID="pressInPlaceRoundFocus" pointerEvents="none" style={[styles.roundFocus, { backgroundColor: rowPressed }]} /> : null}
        </Animated.View>
      </GestureDetector>
    </Pressable>
  );
}

export function GlyphPressFace({ testID, disabled = false, children }: { testID: string; disabled?: boolean; children: ReactNode }) {
  const { held, touch } = usePressTouch(testID, disabled);
  return (
    <GestureDetector gesture={touch}>
      <Animated.View testID="glyphPressFace" collapsable={false}>
        <HeldDown.Provider value={held}>{children}</HeldDown.Provider>
      </Animated.View>
    </GestureDetector>
  );
}

export function PressedGlyph({ style, ...rest }: ComponentProps<typeof Animated.View>) {
  const held = useContext(HeldDown);
  const idle = useSharedValue(0);
  const from = held ?? idle;
  const dim = useAnimatedStyle(() => ({ opacity: pressedOpacity("icon", from.value) }));
  return <Animated.View {...rest} style={[style, dim]} />;
}

const styles = StyleSheet.create({ grow: { flex: 1 }, roundFocus: { ...StyleSheet.absoluteFillObject, borderRadius: 9999 } });
