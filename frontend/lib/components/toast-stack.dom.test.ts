import { expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import ToastStack from "./ToastStack.svelte";
import { toast } from "../stores/toast.svelte.ts";

it("announces messages without taking focus and removes each after four seconds", async () => {
  vi.useFakeTimers();
  const input = document.createElement("input");
  document.body.append(input);
  input.focus();
  const component = mount(ToastStack, { target: document.body });
  try {
    toast.error("Connection failed");
    flushSync();
    const stack = document.querySelector('[role="status"]')!;
    expect(stack.textContent).toContain("Connection failed");
    expect(document.activeElement).toBe(input);

    vi.advanceTimersByTime(2000);
    toast.info("Try again later");
    flushSync();
    expect(stack.querySelector("button, a, [tabindex]")).toBeNull();

    vi.advanceTimersByTime(2000);
    flushSync();
    expect(stack.textContent).not.toContain("Connection failed");
    expect(stack.textContent).toContain("Try again later");

    vi.advanceTimersByTime(2000);
    flushSync();
    expect(stack.textContent?.trim()).toBe("");
    expect(document.activeElement).toBe(input);
  } finally {
    await unmount(component);
    input.remove();
    vi.useRealTimers();
  }
});
