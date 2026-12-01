document.addEventListener("DOMContentLoaded", () => {
  const heroImg = document.getElementById("hero-img");
  const themeBtns = document.querySelectorAll(".theme-btn");

  themeBtns.forEach((btn) => {
    btn.addEventListener("click", () => {
      const isDark = btn.dataset.theme === "dark";
      heroImg.src = isDark ? "/shots/hero-dark.jpg" : "/shots/hero-light.jpg";
      themeBtns.forEach((b) => {
        b.setAttribute("aria-pressed", String(b === btn));
      });
    });
  });

  const lightbox = document.getElementById("lightbox");
  const lightboxImg = document.getElementById("lightbox-img");
  const lightboxCaption = document.getElementById("lightbox-caption");
  const lightboxClose = document.getElementById("lightbox-close");
  let lastTrigger = null;

  function openLightbox(src, caption, trigger) {
    lastTrigger = trigger || null;
    lightboxImg.src = src;
    lightboxCaption.textContent = caption || "TableBricks";
    lightbox.hidden = false;
    lightboxClose.focus();
  }

  function closeLightbox() {
    if (lightbox.hidden) return;
    lightbox.hidden = true;
    lightboxImg.src = "";
    if (lastTrigger && typeof lastTrigger.focus === "function") {
      lastTrigger.focus();
    }
  }

  document.querySelectorAll(".shot-frame").forEach((frame) => {
    frame.addEventListener("click", () => {
      const targetId = frame.dataset.zoomTarget;
      const src = targetId ? document.getElementById(targetId).src : frame.dataset.src;
      openLightbox(src, frame.dataset.caption, frame);
    });
  });

  lightboxClose.addEventListener("click", closeLightbox);
  lightbox.addEventListener("click", (e) => {
    if (e.target === lightbox) closeLightbox();
  });
  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape") closeLightbox();
  });
});
