/* 轻量状态容器：订阅 + 派发，不引框架（§8）。 */

export function createStore(initial) {
  let state = { ...initial };
  const listeners = new Set();

  return {
    get() {
      return state;
    },
    set(patch) {
      const next = typeof patch === "function" ? patch(state) : { ...state, ...patch };
      state = next;
      for (const listener of listeners) {
        try {
          listener(state);
        } catch (error) {
          console.error("store listener failed", error);
        }
      }
    },
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
  };
}
