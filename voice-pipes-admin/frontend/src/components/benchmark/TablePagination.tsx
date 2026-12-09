/**
 * Reusable client-side pagination bar for long benchmark tables/lists.
 *
 * Automatically hides when `totalItems <= minThreshold` (default 10) so
 * short lists stay clutter-free.
 */

import { ChevronLeft, ChevronRight } from 'lucide-react';

interface Props {
  totalItems: number;
  page: number;
  /** Number of items per page, or `0` for "All". */
  pageSize: number;
  onPageChange: (nextPage: number) => void;
  onPageSizeChange: (nextPageSize: number) => void;
  isDark: boolean;
  pageSizeOptions?: number[];
  /** Hide the pagination bar entirely when totalItems <= minThreshold. */
  minThreshold?: number;
}

export default function TablePagination({
  totalItems,
  page,
  pageSize,
  onPageChange,
  onPageSizeChange,
  isDark,
  pageSizeOptions = [10, 25, 50],
  minThreshold = 10,
}: Props) {
  if (totalItems <= minThreshold) return null;

  const effectiveSize = pageSize === 0 ? totalItems : pageSize;
  const totalPages = Math.max(1, Math.ceil(totalItems / effectiveSize));
  const safePage = Math.min(Math.max(1, page), totalPages);
  const startIdx = (safePage - 1) * effectiveSize + 1;
  const endIdx = Math.min(totalItems, safePage * effectiveSize);

  const btnCls = `inline-flex items-center gap-1 px-2 py-1 rounded text-xs border transition-colors disabled:opacity-40 disabled:cursor-not-allowed ${
    isDark
      ? 'border-slate-700 bg-slate-800 text-slate-200 hover:bg-slate-700'
      : 'border-gray-300 bg-white text-gray-700 hover:bg-gray-50'
  }`;

  return (
    <div
      data-testid="table-pagination"
      className={`flex flex-wrap items-center justify-between gap-2 pt-3 mt-2 border-t text-xs ${
        isDark
          ? 'border-slate-700/70 text-slate-400'
          : 'border-gray-200 text-gray-500'
      }`}
    >
      <div className="font-mono text-[11px]">
        Showing {startIdx}–{endIdx} of {totalItems}
      </div>

      <div className="flex flex-wrap items-center gap-3">
        <label className="inline-flex items-center gap-1.5">
          <span>Rows:</span>
          <select
            aria-label="Rows per page"
            value={pageSize}
            onChange={(e) => {
              onPageSizeChange(Number(e.target.value));
              onPageChange(1);
            }}
            className={`rounded px-1.5 py-0.5 text-xs border ${
              isDark
                ? 'bg-slate-800 border-slate-700 text-slate-200'
                : 'bg-white border-gray-300 text-gray-800'
            }`}
          >
            {pageSizeOptions.map((opt) => (
              <option key={opt} value={opt}>
                {opt}
              </option>
            ))}
            <option value={0}>All</option>
          </select>
        </label>

        {totalPages > 1 && (
          <div className="inline-flex items-center gap-1.5">
            <button
              type="button"
              onClick={() => onPageChange(safePage - 1)}
              disabled={safePage <= 1}
              aria-label="Previous page"
              className={btnCls}
            >
              <ChevronLeft size={12} /> Prev
            </button>
            <span className="font-mono text-[11px] px-1">
              {safePage} / {totalPages}
            </span>
            <button
              type="button"
              onClick={() => onPageChange(safePage + 1)}
              disabled={safePage >= totalPages}
              aria-label="Next page"
              className={btnCls}
            >
              Next <ChevronRight size={12} />
            </button>
          </div>
        )}
      </div>
    </div>
  );
}
