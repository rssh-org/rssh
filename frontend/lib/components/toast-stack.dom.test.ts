import { expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import ToastStack from "./ToastStack.svelte";
import { toast } from "../stores/toast.svelte.ts";

it("shows newest messages first without taking focus and removes each after four seconds", async () => {
  vi.useFakeTimers();
  const input = document.createElement("input");
  document.body.append(input);
  input.focus();
  const component = mount(ToastStack, { target: document.body });
  try {
    for (let i = 0; i < 17; i++) toast.info(`Message ${i}`);
    flushSync();
    const stack = document.querySelector('[role="status"]')!;
    expect(stack.children).toHaveLength(17);
    expect(document.activeElement).toBe(input);

    vi.advanceTimersByTime(2000);
    toast.error("Connection failed");
    flushSync();
    expect(stack.firstElementChild?.textContent).toBe("Connection failed");
    expect(stack.querySelector("button, a, [tabindex]")).toBeNull();

    vi.advanceTimersByTime(2000);
    flushSync();
    expect(stack.children).toHaveLength(1);
    expect(stack.textContent?.trim()).toBe("Connection failed");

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
