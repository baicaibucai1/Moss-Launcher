// One store per database. Resolve only after the transaction has committed.
export function imageStore<T>(
  databaseName: string,
  storeName: string,
  key: string,
  change?: T | null,
): Promise<T | undefined> {
  return new Promise((resolve, reject) => {
    const open = indexedDB.open(databaseName, 1);
    open.onerror = () => reject(open.error);
    open.onupgradeneeded = () => open.result.createObjectStore(storeName);
    open.onsuccess = () => {
      const database = open.result;
      try {
        const transaction = database.transaction(storeName, change === undefined ? "readonly" : "readwrite");
        const store = transaction.objectStore(storeName);
        const request = change === undefined ? store.get(key) : change === null ? store.delete(key) : store.put(change, key);
        transaction.oncomplete = () => resolve(change === undefined ? request.result : undefined);
        transaction.onabort = () => reject(transaction.error);
      } catch (error) {
        reject(error);
      } finally {
        database.close();
      }
    };
  });
}
