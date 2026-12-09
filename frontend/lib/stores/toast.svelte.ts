type ToastKind = "error" | "success" | "info";
type ToastItem = { id: number; kind: ToastKind; message: string };

const DISPLAY_MS = 4000;
let items = $state<ToastItem[]>([]);
let nextId = 0;

export function toasts(): readonly ToastItem[] {
    return items;
}

function push(kind: ToastKind, message: string) {
    const id = nextId++;
    items.push({ id, kind, message });
    setTimeout(() => {
        items = items.filter(item => item.id !== id);
    }, DISPLAY_MS);
}

export const toast = {
    error: (message: string) => push("error", message),
    success: (message: string) => push("success", message),
    info: (message: string) => push("info", message),
};
