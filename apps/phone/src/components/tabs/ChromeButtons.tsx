import { StyleSheet, type ViewProps, type ViewStyle } from "react-native";
import { haptics } from "../../state/app/haptics";
import Animated, { useAnimatedStyle, type SharedValue } from "react-native-reanimated";
import { newIncognitoTab, newRegularTab, newTab, reopenLastClosed } from "../../state/browse/store";
import { menuOpenedHaptic } from "../../state/browse/tabMenus";
import { useCanReopen, useIncognito } from "../../state/tabs/hooks";
import { actionWords } from "../../lib/sharedWords";
import { capsule, ChromeSurface, controlSize, iconRoles, PlatePlusGlyph, PlateSymbol, PlateSystemGlyph, PressInPlace, startLayout, type MenuItem, type SymbolName } from "../ui";
import { MenuTrigger } from "../ui/MenuTrigger";
import { PressedGlyph } from "../ui/PressInPlace";

const CIRCLE_SYSTEM_NAMES: Partial<Record<SymbolName, string>> = {
  ellipsis: "ellipsis",
  gearshape: "gearshape",
  laptop: "laptopcomputer",
  magnifyingglass: "magnifyingglass",
  squareOnSquare: "square.on.square",
  squareStack: "square.stack",
  squareGrid2x2: "square.grid.2x2",
};

export const CIRCLE_SYSTEM_GLYPH = 16;

export const CLOSE_ALL_TABS = "Close All Tabs";

export function plusMenuItems(incognito: boolean, canReopen: boolean, onCloseAll?: () => void): MenuItem[] {
  return [
    ...(incognito
      ? [
          { label: actionWords.newTab, icon: iconRoles.newTab, onPress: newRegularTab },
          { label: actionWords.newIncognitoTab, icon: "eyes" as const, onPress: newTab },
        ]
      : [{ label: actionWords.newIncognitoTab, icon: "eyes" as const, onPress: newIncognitoTab }]),
    ...(canReopen ? [{ label: "Reopen Closed Tab", icon: "arrowUturnBackward" as const, onPress: reopenLastClosed }] : []),
    ...(onCloseAll ? ["divider" as const, { label: CLOSE_ALL_TABS, icon: "xmark" as const, destructive: true, onPress: onCloseAll }] : []),
  ];
}

export const plusMenu = (incognito: boolean, canReopen: boolean, onCloseAll?: () => void): MenuItem[] => plusMenuItems(incognito, canReopen, onCloseAll);

type Look = { dark: boolean; incognito?: boolean };

export type GlyphFade = { readonly value: number };

export type ChromeFade = { glassShown?: boolean; glassShownMs?: number; glyphFade?: GlyphFade };

export function FadingGlyphs({ fade, style, ...rest }: ViewProps & { fade?: GlyphFade }) {
  const faded = useAnimatedStyle(() => (fade ? { opacity: fade.value } : {}));
  return <Animated.View {...rest} style={fade ? [style, faded] : style} />;
}

function PressedFadingGlyphs({ fade, style, children, ...rest }: ViewProps & { fade?: GlyphFade }) {
  return (
    <FadingGlyphs {...rest} fade={fade} style={style}>
      <PressedGlyph style={styles.centered}>{children}</PressedGlyph>
    </FadingGlyphs>
  );
}

export function GlassCircleButton({ icon, label, hint, testID, diameter = controlSize.bar, dark, incognito = false, glassShown, glassShownMs, glyphFade, underlay = false, onPress }: Look & ChromeFade & { icon: SymbolName; label: string; hint?: string; testID: string; diameter?: number; underlay?: boolean; onPress: () => void }) {
  const size = { width: diameter, height: diameter };
  return (
    <PressInPlace label={label} hint={hint} onPress={onPress} onPressIn={haptics.barPress} dims="glyph" round style={[styles.centered, size]}>
      <ChromeSurface testID={testID} shape="circle" cornerRadius={capsule(diameter)} incognito={incognito} dark={dark} shown={glassShown} shownMs={glassShownMs} underlay={underlay} style={[styles.centered, size]}>
        <PressedFadingGlyphs testID={`${testID}Glyph`} pointerEvents="none" fade={glyphFade}>
          {CIRCLE_SYSTEM_NAMES[icon] ? (
            <PlateSystemGlyph systemName={CIRCLE_SYSTEM_NAMES[icon]} pointSize={CIRCLE_SYSTEM_GLYPH} weight="medium" name={icon} size={startLayout.circleGlyph} />
          ) : (
            <PlateSymbol name={icon} size={startLayout.circleGlyph} />
          )}
        </PressedFadingGlyphs>
      </ChromeSurface>
    </PressInPlace>
  );
}

export const PLUS_HINT = "Touch and hold for more options.";

export type PlusMenuButtonProps = Look & ChromeFade & { width: number; label: string; testID: string; place: ViewStyle; drawn?: boolean; menusShown?: boolean; frost?: string | null; onMenu?: (open: boolean) => void; onCloseAll?: () => void };

export function PlusMenuButton({ width, label, testID, dark, incognito = false, place, drawn = false, menusShown = true, frost, onMenu, onCloseAll, glassShown, glassShownMs, glyphFade }: PlusMenuButtonProps) {
  const tabIncognito = useIncognito();
  const canReopen = useCanReopen();
  const size = { width, height: controlSize.bar };
  return (
    <MenuTrigger items={plusMenu(tabIncognito, canReopen, onCloseAll)} trigger="longPress" haptic={menuOpenedHaptic} disabled={!menusShown} frost={frost} onOpen={() => onMenu?.(true)} onClose={() => onMenu?.(false)} place={place} drawn={drawn} style={size}>
      {({ onLongPress }) => (
        <PressInPlace label={label} hint={PLUS_HINT} onPress={newTab} onLongPress={onLongPress ?? noop} onPressIn={haptics.barPress} dims="glyph" round style={size}>
          <ChromeSurface testID={testID} shape={width === size.height ? "circle" : "capsule"} cornerRadius={capsule(size.height)} incognito={incognito} dark={dark} shown={glassShown} shownMs={glassShownMs} style={[styles.centered, size]}>
            <PressedFadingGlyphs testID={`${testID}Glyph`} pointerEvents="none" fade={glyphFade}>
              <PlatePlusGlyph />
            </PressedFadingGlyphs>
          </ChromeSurface>
        </PressInPlace>
      )}
    </MenuTrigger>
  );
}

const noop = () => undefined;

const styles = StyleSheet.create({
  centered: { alignItems: "center", justifyContent: "center" },
});
