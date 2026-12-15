"""The edit distance that finds the known name closest to a misspelled one."""

__all__ = ["edit_distance"]


def edit_distance(left: str, right: str) -> int:
    """Levenshtein's distance between `left` and `right`, by code points."""
    previous = list(range(len(right) + 1))
    for row, left_point in enumerate(left):
        current = [row + 1]
        for column, right_point in enumerate(right):
            current.append(
                min(
                    previous[column] + (left_point != right_point),
                    current[column] + 1,
                    previous[column + 1] + 1,
                )
            )
        previous = current
    return previous[len(right)]
