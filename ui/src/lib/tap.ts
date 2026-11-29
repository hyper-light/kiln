/**
 * Taps that choose, in a menu or a dialog: a finger's tap on one of its buttons or items clicks it
 * as the finger lifts. iOS Safari sends a tap's click only once it's sure the tap wasn't a hover,
 * and when anything appears on the page between the touch and that click (a working agent's
 * conversation as it streams) it sends none: the tap does nothing, a menu just stays open. So the
 * click happens here, in the touch's own end (still the person's gesture: a copy works), and the
 * browser's own click of it is cancelled (nothing is chosen twice, nor does a tap go through to
 * what's under a menu as it closes). Fields keep the browser's own handling.
 *
 * Spread on a menu's or a dialog's content element: `<Content {...tapClicks}>`.
 */
import type * as React from "react";

/** What a tap chooses: buttons, links, menu items, and the choices a dialog offers. */
const CHOOSES = 'button, a[href], [role="menuitem"], [role="menuitemcheckbox"], [role="menuitemradio"], [role="radio"], [role="checkbox"], [role="option"], [role="tab"]';
/** Further than this from where it went down (CSS px), the finger moved: a scroll, not a tap. */
const SLOP = 10;
/** Held longer than this (ms), it's a long press, not a tap. */
const LONG = 600;

const downs = new WeakMap<EventTarget, { x: number; y: number; at: number }>();

/** The element a tap that ended on `target`, inside `within`, chooses (none: leave it to the browser). */
export function chosen(target: EventTarget | null, within: Element): HTMLElement | null {
  const el = target instanceof Element ? target.closest<HTMLElement>(CHOOSES) : null;
  if (!el || !within.contains(el)) return null;
  if (el.matches(":disabled") || el.closest('[aria-disabled="true"], [data-disabled]')) return null;
  return el;
}

/** Whether a touch from `down` to its end at `up` (same clock) was a tap. */
export function isTap(down: { x: number; y: number; at: number }, up: { x: number; y: number; at: number }): boolean {
  return Math.hypot(up.x - down.x, up.y - down.y) <= SLOP && up.at - down.at <= LONG;
}

export const tapClicks = {
  onTouchStart(e: React.TouchEvent<HTMLElement>) {
    const t = e.touches[0];
    if (e.touches.length === 1 && t) downs.set(e.currentTarget, { x: t.clientX, y: t.clientY, at: e.timeStamp });
    else downs.delete(e.currentTarget);
  },
  onTouchMove(e: React.TouchEvent<HTMLElement>) {
    const down = downs.get(e.currentTarget);
    const t = e.touches[0];
    if (down && t && !isTap(down, { x: t.clientX, y: t.clientY, at: down.at })) downs.delete(e.currentTarget);
  },
  onTouchCancel(e: React.TouchEvent<HTMLElement>) {
    downs.delete(e.currentTarget);
  },
  onTouchEnd(e: React.TouchEvent<HTMLElement>) {
    const down = downs.get(e.currentTarget);
    downs.delete(e.currentTarget);
    const t = e.changedTouches[0];
    if (!down || !t || e.touches.length > 0 || !isTap(down, { x: t.clientX, y: t.clientY, at: e.timeStamp })) return;
    const el = chosen(e.target, e.currentTarget);
    if (!el) return;
    e.preventDefault();
    el.click();
  },
};
