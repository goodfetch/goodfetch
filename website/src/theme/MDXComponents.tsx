// The components a page's Markdown renders with: the theme's own, with each
// table in a group a keyboard can focus and scroll sideways (WCAG 2.1.1), and
// each Twoslash-checked code block carrying accessible rendered hover type info
// (ADR 0068).
import MDXComponents from "@theme-original/MDXComponents";
import type { ComponentProps, ReactNode } from "react";
import { parseTwoslashHovers } from "../twoslash-hovers.ts";

type CodeProps = ComponentProps<"code"> & {
  "data-twoslash-hovers"?: string | undefined;
};

function Table(props: ComponentProps<"table">): ReactNode {
  return (
    <div className="table-scroll" role="group" aria-label="Table" tabIndex={0}>
      <table {...props} />
    </div>
  );
}

function Code(props: CodeProps): ReactNode {
  const { "data-twoslash-hovers": rawHovers, ...rest } = props;
  const hovers = parseTwoslashHovers(rawHovers);
  const OriginalCode = MDXComponents.code;
  if (hovers.length === 0) {
    return <OriginalCode {...rest} />;
  }
  return (
    <div className="twoslash-code-block" data-twoslash-hovers={rawHovers}>
      <OriginalCode {...rest} />
      <details className="twoslash-hovers">
        <summary className="twoslash-hovers__summary">Type information ({hovers.length})</summary>
        <dl className="twoslash-hovers__list">
          {hovers.map((hover) => (
            <div
              className="twoslash-hovers__item"
              key={`${hover.line}:${hover.character}:${hover.target}`}
            >
              <dt className="twoslash-hovers__target">
                <code>{hover.target}</code>
              </dt>
              <dd className="twoslash-hovers__type">
                <code>{hover.text}</code>
                {hover.docs === undefined ? null : (
                  <p className="twoslash-hovers__docs">{hover.docs}</p>
                )}
              </dd>
            </div>
          ))}
        </dl>
      </details>
    </div>
  );
}

const components: typeof MDXComponents = {
  ...MDXComponents,
  table: Table,
  code: Code,
};

export default components;
