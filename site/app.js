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

  document.querySelectorAll(".shot-frame").forEach((frame) => {
    frame.addEventListener("click", () => {
      const screenshot = frame.querySelector("img");
      lightboxImg.src = screenshot.src;
      lightboxImg.alt = screenshot.alt;
      lightboxCaption.textContent = frame.dataset.caption;
      // Some browsers don't focus buttons on pointer clicks. Give the dialog a return target.
      frame.focus({ preventScroll: true });
      lightbox.showModal();
    });
  });

  lightboxClose.addEventListener("click", () => lightbox.close());
  lightbox.addEventListener("click", (e) => {
    if (e.target === lightbox) lightbox.close();
  });
});
