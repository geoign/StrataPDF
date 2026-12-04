/* StrataPDF: run a page with a cookie, so that another thread can stop a page whose
 * interpretation takes too long (see `text_page_within` in doc.rs). The bodies follow
 * MuPDF's fz_new_stext_page_from_page_with_cookie and fz_new_display_list_from_page
 * (util.c), the second with the cookie passed on. A page whose run the cookie stopped
 * comes back as NULL with *cut set: a structured-text page is then not closed, since
 * closing it runs the page analysis (segmentation, paragraphs), which the cookie does
 * not stop and which a complete page is still given. fz_try turns an error into NULL
 * and its message instead of unwinding through Rust. Licensed under
 * AGPL-3.0-or-later like StrataPDF. */
#include <string.h>
#include "mupdf/fitz.h"

static void strata_copy_message(fz_context *ctx, char *err, int err_len)
{
	const char *msg = fz_caught_message(ctx);
	if (err && err_len > 0)
	{
		strncpy(err, msg ? msg : "", (size_t)err_len - 1);
		err[err_len - 1] = 0;
	}
}

/* As fz_new_stext_page_from_page with the options mupdf-rs's Page::to_text_page passes
 * (flags only). */
fz_stext_page *strata_stext_page_with_cookie(fz_context *ctx, fz_page *page, int flags, fz_cookie *cookie, int *cut, char *err, int err_len)
{
	fz_stext_page *text = NULL;
	fz_device *dev = NULL;
	fz_stext_options opts;
	memset(&opts, 0, sizeof opts);
	opts.flags = flags;
	*cut = 0;
	fz_var(text);
	fz_var(dev);
	fz_try(ctx)
	{
		text = fz_new_stext_page(ctx, fz_bound_page(ctx, page));
		dev = fz_new_stext_device(ctx, text, &opts);
		fz_run_page_contents(ctx, page, dev, fz_identity, cookie);
		if (cookie && cookie->abort)
		{
			/* Dropped without the analysis (and without the "unclosed device" warning). */
			*cut = 1;
			dev->close_device = NULL;
		}
		else
			fz_close_device(ctx, dev);
	}
	fz_always(ctx)
		fz_drop_device(ctx, dev);
	fz_catch(ctx)
	{
		strata_copy_message(ctx, err, err_len);
		fz_drop_stext_page(ctx, text);
		text = NULL;
	}
	if (*cut)
	{
		fz_drop_stext_page(ctx, text);
		text = NULL;
	}
	return text;
}

/* As fz_new_display_list_from_page (annots) or fz_new_display_list_from_page_contents. */
fz_display_list *strata_display_list_with_cookie(fz_context *ctx, fz_page *page, int annots, fz_cookie *cookie, int *cut, char *err, int err_len)
{
	fz_display_list *list = NULL;
	fz_device *dev = NULL;
	*cut = 0;
	fz_var(list);
	fz_var(dev);
	fz_try(ctx)
	{
		list = fz_new_display_list(ctx, fz_bound_page(ctx, page));
		dev = fz_new_list_device(ctx, list);
		if (annots)
			fz_run_page(ctx, page, dev, fz_identity, cookie);
		else
			fz_run_page_contents(ctx, page, dev, fz_identity, cookie);
		if (cookie && cookie->abort)
			*cut = 1;
		fz_close_device(ctx, dev);
	}
	fz_always(ctx)
		fz_drop_device(ctx, dev);
	fz_catch(ctx)
	{
		strata_copy_message(ctx, err, err_len);
		fz_drop_display_list(ctx, list);
		list = NULL;
	}
	if (*cut)
	{
		fz_drop_display_list(ctx, list);
		list = NULL;
	}
	return list;
}
