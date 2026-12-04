Prune every test that guards no behavior.

## Find what each test depends on

Keep a test only if it checks intended behavior. The test should change only
when that behavior changes and fail only when it regresses.

If another test already guards the same behavior, prune the copy.

### Tests for removed code

These tests assert that removed code stays gone.

- A feature was removed, and tests assert it's gone.
- A module was moved, and a test asserts it's absent from its old path.

### Tests that can't catch a regression

- It checks built-in browser behavior, such as a `<button>` rendering or a click
  event firing.
- It mocks the unit under test, then asserts what the mock returns.
- It asserts what the type system already guarantees.

### Tests tied to the implementation

These tests can fail after a refactor that preserves behavior.

- It computes the expected value with the same logic as the code under test, so
  a wrong result can still pass.
- It asserts private state, internal call order, or which helper was invoked.

## Prune

- Delete tests that cover no intended behavior.
- If a test also covers behavior callers rely on, rewrite it to check that
  behavior.
- Delete production code that only existed for the tests you removed.

## Example

```diff
--- a/pricing.test.ts
+++ b/pricing.test.ts
@@ rewritten: the expected value repeated the code's logic @@
 test("applies the discount", () => {
-  const price = 100;
-  expect(applyDiscount(price, 0.2)).toBe(price - price * 0.2);
+  expect(applyDiscount(100, 0.2)).toBe(80);
 });
--- a/cart.test.ts
+++ b/cart.test.ts
@@ rewritten against what callers see: it asserted private state @@
 test("adds an item to the cart", () => {
   const cart = new Cart();
   cart.add(book);
-  expect(cart._items.length).toBe(1);
+  expect(cart.total()).toBe(book.price);
 });
@@ deleted: checkout.test.ts already guards the same total @@
-test("total includes tax", () => {
-  expect(cartTotal([book], { tax: 0.1 })).toBe(11);
-});
--- a/export.test.ts
+++ b/export.test.ts
@@ deleted: it guards code that no longer exists @@
-test("legacy exporter is gone", () => {
-  expect(existsSync("src/export/legacy.ts")).toBe(false);
-});
--- a/session.test.ts
+++ b/session.test.ts
@@ deleted, with the production code that only existed for it @@
-test("clears the cache", () => {
-  _resetCacheForTests();
-  expect(_getCacheSize()).toBe(0);
-});
--- a/session.ts
+++ b/session.ts
@@ @@
-export function _resetCacheForTests() { cache.clear(); }
-export function _getCacheSize() { return cache.size; }
```
