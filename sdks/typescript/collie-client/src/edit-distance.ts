/** Levenshtein's distance between `left` and `right`, by code points. */
export function editDistance(left: string, right: string): number {
  const rightPoints = Array.from(right);
  let previous = Array.from({ length: rightPoints.length + 1 }, (_, column) => column);
  for (const [row, leftPoint] of Array.from(left).entries()) {
    const current = [row + 1];
    for (const [column, rightPoint] of rightPoints.entries()) {
      current.push(
        Math.min(
          (previous[column] ?? 0) + (leftPoint === rightPoint ? 0 : 1),
          (current[column] ?? 0) + 1,
          (previous[column + 1] ?? 0) + 1,
        ),
      );
    }
    previous = current;
  }
  return previous[rightPoints.length] ?? 0;
}
