import { createRouter, createWebHashHistory } from 'vue-router'
import { useSession } from './stores/session'

// Hash history: the panel is served from a single /management.html route.
const router = createRouter({
  history: createWebHashHistory(),
  routes: [
    { path: '/', redirect: '/usage' },
    { path: '/login', component: () => import('./views/LoginView.vue') },
    { path: '/usage', component: () => import('./views/UsageView.vue') },
    { path: '/events', component: () => import('./views/EventsView.vue') },
    { path: '/pricing', component: () => import('./views/PricingView.vue') },
  ],
})

router.beforeEach((to) => (to.path === '/login' || useSession().key ? true : '/login'))

export default router
