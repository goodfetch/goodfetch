// Uses JSX accessibility violations oxlint must refuse in `website/` TSX
// (ADR 0073): missing alt text, ambiguous link text, non-interactive
// tabIndex on a div, and a redundant ARIA role where a semantic tag exists,
// while allowing a focusable scrollable `<figure aria-label="Table">`.
import type { ReactNode } from "react";

export function Violations(): ReactNode {
  return (
    <div role="group" aria-label="Table" tabIndex={0}>
      <img src="/logo.png" />
      <a href="/docs">click here</a>
    </div>
  );
}

export function ScrollableTable(): ReactNode {
  return (
    <figure className="table-scroll" aria-label="Table" tabIndex={0}>
      <table>
        <tbody>
          <tr>
            <td>ok</td>
          </tr>
        </tbody>
      </table>
    </figure>
  );
}
