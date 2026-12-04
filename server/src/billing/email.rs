//! Render verified billing facts into matching plain-text and HTML notices.
use std::fmt::Write;

pub(crate) struct EmailTemplate {
    pub subject: String,
    pub note: String,
    pub brand: String,
    pub logo: String,
    pub accent: String,
    pub font: String,
}

pub(crate) struct BillingEmail<'a> {
    pub kind: &'a str,
    pub merchant: &'a str,
    pub customer: &'a str,
    pub description: &'a str,
    pub amount: &'a str,
    pub due: Option<&'a str>,
    pub breakdown: &'a [(&'static str, String)],
    pub invoice_ref: &'a str,
    pub refund_ref: Option<&'a str>,
    pub hosted_url: &'a str,
    pub sandbox: bool,
}

fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn https_link(value: &str) -> Option<reqwest::Url> {
    let url = reqwest::Url::parse(value).ok()?;
    (url.scheme() == "https"
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}

impl BillingEmail<'_> {
    pub fn render(&self, custom: Option<EmailTemplate>) -> (String, String, String) {
        let (heading, intro, amount_label, action) = match self.kind {
            "receipt" => (
                "Payment received",
                "Thank you. Your payment has been confirmed.",
                "Amount paid",
                "View invoice",
            ),
            "refund" => (
                "Refund confirmed",
                "Your payment provider confirmed the refund to your original payment method.",
                "Amount refunded",
                "View invoice",
            ),
            "reminder" => (
                "Payment reminder",
                "This invoice is still open. If your payment is already processing, you can ignore this reminder.",
                "Amount due",
                "View and pay invoice",
            ),
            _ => (
                "Your invoice is ready",
                "You can review the full invoice before you pay.",
                "Amount due",
                "View and pay invoice",
            ),
        };
        let merchant = custom
            .as_ref()
            .map(|template| template.brand.trim())
            .filter(|name| !name.is_empty())
            .unwrap_or(self.merchant);
        let accent = custom
            .as_ref()
            .map(|template| template.accent.as_str())
            .filter(|color| {
                color.len() == 7
                    && color.starts_with('#')
                    && color.as_bytes()[1..].iter().all(u8::is_ascii_hexdigit)
            })
            .unwrap_or("#492449");
        let heading_font = match custom.as_ref().map(|template| template.font.as_str()) {
            Some("system") => "Arial,sans-serif",
            Some("mono") => "Courier New,monospace",
            _ => "Georgia,serif",
        };
        let logo_url = custom
            .as_ref()
            .and_then(|template| https_link(&template.logo))
            .or_else(|| {
                merchant
                    .eq_ignore_ascii_case("JITPOMI")
                    .then(|| https_link("https://jitpomi.com/assets/jitpomi.png"))
                    .flatten()
            });
        let default_subject = match self.kind {
            "receipt" => format!("Payment received from {}", merchant),
            "refund" => format!("Refund confirmed by {}", merchant),
            "reminder" => format!("Payment reminder from {}", merchant),
            _ => format!("Your invoice from {}", merchant),
        };
        let (subject, note) = custom
            .as_ref()
            .map(|template| (template.subject.clone(), template.note.as_str()))
            .unwrap_or((default_subject, ""));
        // Names and template values can come from merchant input.
        let subject = subject.replace(['\r', '\n'], " ");
        let subject = if self.sandbox {
            format!("[Sample] {subject}")
        } else {
            subject
        };
        let mut facts = vec![("For", self.description)];
        if let Some(due) = self.due {
            facts.push(("Due date", due));
        }
        facts.extend(
            self.breakdown
                .iter()
                .map(|(label, value)| (*label, value.as_str())),
        );
        facts.push(("Billed to", self.customer));
        facts.push(("Invoice reference", self.invoice_ref));
        if let Some(reference) = self.refund_ref {
            facts.push(("Refund reference", reference));
        }
        let mut text = format!(
            "{}\n\n{heading}\n{intro}\n\n{amount_label}: {}\n",
            merchant, self.amount
        );
        let sandbox_text = "Sample only. No payment is needed.";
        let sandbox_banner = if self.sandbox {
            let _ = writeln!(text, "{sandbox_text}");
            format!(r#"<p style="font-size:13px;color:#774817;margin:0 0 14px">{sandbox_text}</p>"#)
        } else {
            String::new()
        };
        let mut rows = String::new();
        for (label, value) in facts {
            if value.trim().is_empty() {
                continue;
            }
            let _ = writeln!(text, "{label}: {value}");
            let _ = write!(
                rows,
                r#"<tr><th scope="row" align="left" style="padding:8px 12px 8px 0;font-size:14px;color:#46536a;vertical-align:top">{label}</th><td style="padding:8px 0;font-size:14px;overflow-wrap:anywhere;word-break:break-word">{}</td></tr>"#,
                escape(value)
            );
        }
        let cta = if let Some(link) = https_link(self.hosted_url) {
            let _ = write!(text, "\n{action}: {link}\n");
            format!(
                r#"<p style="margin:22px 0"><a href="{}" style="display:inline-block;background:#492449;color:#fff;text-decoration:none;font-weight:bold;font-size:15px;padding:13px 19px;border-radius:3px">{action}</a></p>"#,
                escape(link.as_str())
            )
        } else {
            String::new()
        };
        let note = if note.trim().is_empty() {
            String::new()
        } else {
            let _ = write!(text, "\n{note}\n");
            let paragraphs = escape(note).replace("\r\n", "\n").replace('\n', "<br>");
            format!(
                r#"<p style="margin:16px 0;color:#46536a;overflow-wrap:anywhere">{paragraphs}</p>"#
            )
        };
        let help = "Questions about this invoice? Contact the business that sent it and include the invoice reference.";
        let _ = write!(text, "\n{help}\n");
        let logo = logo_url.map(|url| format!(
            r#"<img src="{}" alt="" width="30" height="30" style="vertical-align:middle;margin-right:8px;object-fit:contain">"#,
            escape(url.as_str())
        )).unwrap_or_default();
        let html = format!(
            r#"<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>{heading}</title></head>
<body style="margin:0;background:#f6f3ee;color:#241d24;font:16px/1.55 Arial,sans-serif">
<table role="presentation" width="100%" cellspacing="0" cellpadding="0"><tr><td align="center" style="padding:24px 12px">
<table role="presentation" width="100%" cellspacing="0" cellpadding="0" style="max-width:560px;background:#fffdf9;border:1px solid {accent}">
<tr><td style="padding:24px 22px 28px;text-align:left">
<p style="margin:0 0 18px;color:#492449;font-weight:bold;overflow-wrap:anywhere">{logo}{merchant}</p>
{sandbox_banner}
<h1 style="font:bold 30px/1.15 {heading_font};margin:0 0 18px">{heading}</h1>
<p style="margin:0;color:#514951;font-size:14px">{amount_label}</p>
<p style="margin:0 0 16px;font:bold 34px/1.2 Arial,sans-serif">{amount}</p>
<table width="100%" cellspacing="0" cellpadding="0" style="table-layout:fixed;border-top:1px solid #d8cfd5;border-bottom:1px solid #d8cfd5">
<colgroup><col style="width:38%"><col></colgroup>{rows}</table>
{cta}
<p style="margin:14px 0 0;color:#514951">{intro}</p>
{note}
<p style="margin:22px 0 0;border-top:1px solid #d8cfd5;padding-top:13px;font-size:14px;color:#514951">{help}</p>
</td></tr></table>
</td></tr></table>
</body></html>"#,
            merchant = escape(merchant),
            amount = escape(self.amount)
        );
        (subject, text, html)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_and_text_keep_verified_facts_and_only_link_safe_urls() {
        let mut message = BillingEmail {
            kind: "invoice",
            merchant: "Shop <test>",
            customer: "Buyer & Co",
            description: "<script>alert(1)</script>",
            amount: "USD 1.00",
            due: Some("Dec 10, 2026"),
            breakdown: &[],
            invoice_ref: "invoice-test",
            refund_ref: None,
            hosted_url: "https://invoice.stripe.com/i/test?a=1&b=2",
            sandbox: true,
        };
        let (subject, text, html) = message.render(Some(EmailTemplate {
            subject: "Invoice\nfrom shop".into(),
            note: "<img src=x>\nHello".into(),
            brand: "Custom & Co".into(),
            logo: "https://example.test/logo.png".into(),
            accent: "#234567".into(),
            font: "system".into(),
        }));
        assert!(subject.starts_with("[Sample] ") && !subject.contains('\n'));
        assert!(text.contains("Amount due: USD 1.00") && text.contains("invoice-test"));
        assert!(html.contains("View and pay invoice") && html.contains("a=1&amp;b=2"));
        assert!(html.contains("&lt;script&gt;") && html.contains("&lt;img"));
        assert!(!html.contains("<script>") && !html.contains("<img src=x>"));
        assert!(html.contains("https://example.test/logo.png") && html.contains("#234567"));
        assert!(html.contains("Custom &amp; Co") && html.contains("30px/1.15 Arial"));
        assert!(!html.contains("jitpomi.com/assets/jitpomi.png"));
        message.merchant = "JITPOMI";
        let (_, _, branded) = message.render(None);
        assert!(branded.contains("https://jitpomi.com/assets/jitpomi.png"));
        message.merchant = "Shop <test>";
        message.kind = "refund";
        message.refund_ref = Some("refund-test");
        message.hosted_url = "javascript:alert(1)";
        let (_, text, html) = message.render(None);
        assert!(text.contains("refund-test") && html.contains("Amount refunded"));
        assert!(!html.contains("href=") && !text.contains("javascript:"));
    }
}
