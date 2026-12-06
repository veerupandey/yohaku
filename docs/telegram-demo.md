# Yohaku from Telegram

[Watch the 15-second iPhone demo](yohaku-telegram-demo.mp4). The video cuts between the native Telegram and GitHub views and closes on the passing check.

- A plain message asks for an Instagram ad for Bare & Fair’s saffron face oil. Yohaku uses the product photo from the site, checks the PNG, and sends the finished image in the same chat. [Bare & Fair’s product page](https://bareandfair.ca/products/saffron-turmeric-face-oil)
- The recording reopens the earlier `/fix` request for a square-root regression. The agent chose a patch, and the relay ran the check in a clean checkout before opening the draft and sending its link. [Failing baseline](https://github.com/veerupandey/sqrt_test/actions/runs/47555701361) · [Draft PR #2](https://github.com/veerupandey/sqrt_test/pull/2) · [Passing CI](https://github.com/veerupandey/sqrt_test/actions/runs/47556540894/job/145787964430)

The earlier [restart recovery pilot](https://github.com/veerupandey/sqrt_test/pull/1) resumed the worker under the same run ID and recovered the same draft after a relay restart.

[Set up your own Telegram bot](away-controls.md#set-up-telegram) or [connect a repository for `/fix`](away-controls.md#fix-a-github-check-from-telegram).
