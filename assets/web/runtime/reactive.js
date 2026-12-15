// NSH 浏览器端细粒度响应式内核（Solid 语义：signal / computed / effect / batch / Owner / split / merge）

let currentComputation = null;
let currentOwner = null;
let batchDepth = 0;
let pendingQueue = new Set();
let flushing = false;

function cleanupComputation(comp) {
  if (comp.deps) {
    for (const dep of comp.deps) {
      dep.delete(comp);
    }
    comp.deps.clear();
  }
  disposeOwnerChildren(comp);
}

function disposeOwnerChildren(owner) {
  if (owner.children) {
    const kids = owner.children;
    owner.children = [];
    for (let i = kids.length - 1; i >= 0; i--) {
      disposeOwner(kids[i]);
    }
  }
  if (owner.cleanups) {
    const fns = owner.cleanups;
    owner.cleanups = [];
    for (let i = fns.length - 1; i >= 0; i--) {
      try {
        fns[i]();
      } catch (err) {
        console.error("[nsh-reactive] cleanup error:", err);
      }
    }
  }
}

export function disposeOwner(owner) {
  if (!owner || owner.disposed) return;
  owner.disposed = true;
  if (owner.deps) {
    for (const dep of owner.deps) {
      dep.delete(owner);
    }
    owner.deps.clear();
  }
  disposeOwnerChildren(owner);
}

export function getOwner() {
  return currentOwner;
}

export function onCleanup(fn) {
  if (typeof fn !== "function") return;
  if (currentOwner) {
    if (!currentOwner.cleanups) currentOwner.cleanups = [];
    currentOwner.cleanups.push(fn);
  }
}

export function createRoot(fn) {
  const owner = {
    parent: currentOwner,
    children: [],
    cleanups: [],
    disposed: false,
  };
  const prevOwner = currentOwner;
  const prevComp = currentComputation;
  currentOwner = owner;
  currentComputation = null;
  try {
    return fn(() => disposeOwner(owner));
  } finally {
    currentOwner = prevOwner;
    currentComputation = prevComp;
  }
}

export function runWithOwner(owner, fn) {
  const prevOwner = currentOwner;
  currentOwner = owner;
  try {
    return fn();
  } finally {
    currentOwner = prevOwner;
  }
}

export function untrack(fn) {
  const prev = currentComputation;
  currentComputation = null;
  try {
    return fn();
  } finally {
    currentComputation = prev;
  }
}

function flushQueue() {
  if (flushing) return;
  flushing = true;
  try {
    let guard = 0;
    while (pendingQueue.size > 0) {
      if (++guard > 1000) {
        console.error("[nsh-reactive] infinite effect cycle detected");
        pendingQueue.clear();
        break;
      }
      const batch = Array.from(pendingQueue);
      pendingQueue.clear();
      for (const comp of batch) {
        if (!comp.disposed) {
          comp.run();
        }
      }
    }
  } finally {
    flushing = false;
  }
}

export function batch(fn) {
  batchDepth++;
  try {
    return fn();
  } finally {
    batchDepth--;
    if (batchDepth === 0 && pendingQueue.size > 0) {
      flushQueue();
    }
  }
}

export function signal(initialValue) {
  let value = initialValue;
  const subs = new Set();

  function read() {
    if (currentComputation && !currentComputation.disposed) {
      subs.add(currentComputation);
      currentComputation.deps.add(subs);
    }
    return value;
  }

  read.set = function set(next) {
    if (Object.is(value, next)) return value;
    value = next;
    if (subs.size === 0) return value;
    const snapshot = Array.from(subs);
    if (batchDepth > 0 || flushing) {
      for (const comp of snapshot) {
        if (!comp.disposed) pendingQueue.add(comp);
      }
    } else {
      for (const comp of snapshot) {
        if (!comp.disposed) pendingQueue.add(comp);
      }
      flushQueue();
    }
    return value;
  };

  read.update = function update(fn) {
    return read.set(fn(value));
  };

  read.peek = function peek() {
    return value;
  };

  read.__isSignal = true;
  return read;
}

export function effect(fn) {
  const comp = {
    parent: currentOwner,
    children: [],
    cleanups: [],
    deps: new Set(),
    disposed: false,
    run() {
      if (comp.disposed) return;
      cleanupComputation(comp);
      const prevComp = currentComputation;
      const prevOwner = currentOwner;
      currentComputation = comp;
      currentOwner = comp;
      try {
        fn();
      } catch (err) {
        console.error("[nsh-reactive] effect error:", err);
      } finally {
        currentComputation = prevComp;
        currentOwner = prevOwner;
      }
    },
  };
  if (currentOwner) {
    if (!currentOwner.children) currentOwner.children = [];
    currentOwner.children.push(comp);
  }
  comp.run();
  return () => disposeOwner(comp);
}

export function computed(fn) {
  const sig = signal(undefined);
  effect(() => {
    sig.set(fn());
  });
  return () => sig();
}

/**
 * 保留响应式 getter 描述符地拆分 props：`const [local, rest] = split(props, ["class", "style"])`
 */
export function split(props, keys) {
  const src = props || {};
  const keySet = new Set(Array.isArray(keys) ? keys : []);

  const makeSlice = (include) =>
    new Proxy(
      {},
      {
        get(_t, prop) {
          if (typeof prop === "symbol") return Reflect.get(src, prop);
          if (keySet.has(prop) !== include) return undefined;
          return src[prop];
        },
        has(_t, prop) {
          if (typeof prop === "symbol") return false;
          return keySet.has(prop) === include && prop in src;
        },
        ownKeys() {
          return Reflect.ownKeys(src).filter(
            (k) => typeof k === "string" && keySet.has(k) === include
          );
        },
        getOwnPropertyDescriptor(_t, prop) {
          if (typeof prop !== "string" || keySet.has(prop) !== include) return undefined;
          const desc = Object.getOwnPropertyDescriptor(src, prop);
          if (desc) return { ...desc, configurable: true };
          if (prop in src) {
            return {
              enumerable: true,
              configurable: true,
              get: () => src[prop],
            };
          }
          return undefined;
        },
      }
    );

  return [makeSlice(true), makeSlice(false)];
}

/**
 * 懒合并多个 props 对象（右侧覆盖左侧，完整保留响应式 getter）
 */
export function merge(...sources) {
  const list = sources.filter((s) => s && typeof s === "object");
  if (list.length === 0) return {};
  if (list.length === 1) return list[0];

  return new Proxy(
    {},
    {
      get(_t, prop) {
        for (let i = list.length - 1; i >= 0; i--) {
          if (prop in list[i]) return list[i][prop];
        }
        return undefined;
      },
      has(_t, prop) {
        for (let i = list.length - 1; i >= 0; i--) {
          if (prop in list[i]) return true;
        }
        return false;
      },
      ownKeys() {
        const seen = new Set();
        for (const obj of list) {
          for (const k of Reflect.ownKeys(obj)) seen.add(k);
        }
        return Array.from(seen);
      },
      getOwnPropertyDescriptor(_t, prop) {
        for (let i = list.length - 1; i >= 0; i--) {
          if (prop in list[i]) {
            const desc = Object.getOwnPropertyDescriptor(list[i], prop);
            if (desc) return { ...desc, configurable: true };
            return {
              enumerable: true,
              configurable: true,
              get: () => list[i][prop],
            };
          }
        }
        return undefined;
      },
    }
  );
}
